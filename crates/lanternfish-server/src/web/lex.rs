//! The lexical highlighter (design `web-ui.md` §4.2, OD3).
//!
//! - **Chosen by path only,** through the `lang:` table (`crate::lang`),
//!   never by content. A path with no listed language, and every language
//!   without rules here (markdown, text), is plain text.
//! - **Token classes:** comment `t-c`, string `t-s`, number `t-n`, keyword
//!   `t-k`; everything else is plain. Rules come in families: C-like
//!   (`//`, `/* */`), hash comments, SQL (`--`, `/* */`), markup (`<!--
//!   -->` only) and JSON.
//! - **One pass, no regex, no backtracking.** Each step moves forward at
//!   least one byte, and a token start is checked against at most three
//!   bytes, so the time is linear in the line whatever the content.
//!   Keywords are found by binary search in a sorted table.
//! - **State across lines** only for constructs that span lines (block
//!   comments, Go and JavaScript backtick strings, Python and TOML triple
//!   quotes). A single-line string left open ends at the end of its line.
//!   The caller resets the state when lines may have been cut.
//! - **Decoration only.** Spans are byte ranges that start and end at
//!   ASCII delimiters or at the end of the line, so they always fall on
//!   character boundaries. Highlighting never changes, hides or reorders
//!   text: the writer emits every byte either way.

use crate::lang::LANGS;

const T_COMMENT: &str = "<span class=\"t-c\">";
const T_STRING: &str = "<span class=\"t-s\">";
const T_NUMBER: &str = "<span class=\"t-n\">";
const T_KEYWORD: &str = "<span class=\"t-k\">";

/// One language's rules.
#[derive(Debug)]
struct Rules {
    /// Line comment openers.
    line: &'static [&'static str],
    /// Block comment `(open, close)`.
    block: Option<(&'static str, &'static str)>,
    /// Single-line string quotes.
    quotes: &'static [u8],
    /// Multi-line strings `(open, close)`, checked before `quotes`.
    long: &'static [(&'static str, &'static str)],
    /// `#` starts a comment only at the start or after a byte that cannot
    /// end a word (shell, YAML, makefiles: `a#b` is not a comment).
    hash_after_space: bool,
    /// Keywords, sorted.
    keywords: &'static [&'static str],
    /// Numbers are coloured.
    numbers: bool,
}

const C_KW: &[&str] = &[
    "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
    "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register",
    "restrict", "return", "short", "signed", "sizeof", "static", "struct", "switch", "typedef",
    "union", "unsigned", "void", "volatile", "while",
];
const CPP_KW: &[&str] = &[
    "auto",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "constexpr",
    "continue",
    "default",
    "delete",
    "do",
    "double",
    "else",
    "enum",
    "explicit",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "namespace",
    "new",
    "noexcept",
    "nullptr",
    "operator",
    "override",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "template",
    "this",
    "throw",
    "true",
    "try",
    "typedef",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "while",
];
const CS_KW: &[&str] = &[
    "abstract",
    "as",
    "async",
    "await",
    "base",
    "bool",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "else",
    "enum",
    "false",
    "finally",
    "for",
    "foreach",
    "if",
    "in",
    "int",
    "interface",
    "internal",
    "is",
    "namespace",
    "new",
    "null",
    "out",
    "override",
    "private",
    "protected",
    "public",
    "readonly",
    "ref",
    "return",
    "sealed",
    "static",
    "string",
    "struct",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "using",
    "var",
    "virtual",
    "void",
    "while",
];
const GO_KW: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "false",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "nil",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "true",
    "type",
    "var",
];
const JAVA_KW: &[&str] = &[
    "abstract",
    "boolean",
    "break",
    "case",
    "catch",
    "class",
    "continue",
    "default",
    "do",
    "else",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "for",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "throws",
    "true",
    "try",
    "void",
    "while",
];
const JS_KW: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];
const KOTLIN_KW: &[&str] = &[
    "break",
    "class",
    "continue",
    "data",
    "do",
    "else",
    "false",
    "for",
    "fun",
    "if",
    "import",
    "in",
    "interface",
    "is",
    "null",
    "object",
    "override",
    "package",
    "private",
    "return",
    "this",
    "true",
    "val",
    "var",
    "when",
    "while",
];
const SCALA_KW: &[&str] = &[
    "case", "class", "def", "do", "else", "extends", "false", "for", "if", "implicit", "import",
    "lazy", "match", "new", "null", "object", "override", "package", "private", "return", "sealed",
    "this", "trait", "true", "type", "val", "var", "while", "with", "yield",
];
const SWIFT_KW: &[&str] = &[
    "break",
    "case",
    "class",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "enum",
    "extension",
    "false",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "let",
    "nil",
    "private",
    "protocol",
    "public",
    "return",
    "self",
    "static",
    "struct",
    "switch",
    "throw",
    "true",
    "try",
    "var",
    "where",
    "while",
];
const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use",
    "where", "while",
];
const PHP_KW: &[&str] = &[
    "array",
    "as",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "echo",
    "else",
    "elseif",
    "extends",
    "false",
    "finally",
    "for",
    "foreach",
    "function",
    "if",
    "implements",
    "interface",
    "namespace",
    "new",
    "null",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "switch",
    "throw",
    "true",
    "try",
    "use",
    "while",
];
const PROTO_KW: &[&str] = &[
    "bool", "bytes", "double", "enum", "false", "float", "import", "int32", "int64", "map",
    "message", "oneof", "option", "optional", "package", "repeated", "reserved", "returns", "rpc",
    "service", "string", "syntax", "true", "uint32", "uint64",
];
const PY_KW: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];
const RUBY_KW: &[&str] = &[
    "begin", "break", "case", "class", "def", "do", "else", "elsif", "end", "ensure", "false",
    "for", "if", "in", "module", "next", "nil", "not", "or", "redo", "require", "rescue", "retry",
    "return", "self", "super", "then", "true", "unless", "until", "when", "while", "yield",
];
const SH_KW: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in",
    "local", "return", "then", "until", "while",
];
const SQL_KW: &[&str] = &[
    "AND", "AS", "BY", "CREATE", "DELETE", "DROP", "FROM", "GROUP", "INSERT", "INTO", "JOIN",
    "LEFT", "LIMIT", "NOT", "NULL", "ON", "OR", "ORDER", "SELECT", "SET", "TABLE", "UPDATE",
    "VALUES", "WHERE", "and", "as", "by", "create", "delete", "drop", "from", "group", "insert",
    "into", "join", "left", "limit", "not", "null", "on", "or", "order", "select", "set", "table",
    "update", "values", "where",
];
const DOCKER_KW: &[&str] = &[
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "LABEL",
    "RUN",
    "USER",
    "VOLUME",
    "WORKDIR",
];
const LITERALS: &[&str] = &["false", "null", "true"];
const NONE: &[&str] = &[];

const fn c_like(keywords: &'static [&'static str]) -> Rules {
    Rules {
        line: &["//"],
        block: Some(("/*", "*/")),
        quotes: b"\"'",
        long: &[],
        hash_after_space: false,
        keywords,
        numbers: true,
    }
}

const fn hash(keywords: &'static [&'static str], after_space: bool) -> Rules {
    Rules {
        line: &["#"],
        block: None,
        quotes: b"\"'",
        long: &[],
        hash_after_space: after_space,
        keywords,
        numbers: true,
    }
}

const C: Rules = c_like(C_KW);
const CPP: Rules = c_like(CPP_KW);
const CS: Rules = c_like(CS_KW);
const JAVA: Rules = c_like(JAVA_KW);
const KOTLIN: Rules = c_like(KOTLIN_KW);
const SCALA: Rules = c_like(SCALA_KW);
const SWIFT: Rules = c_like(SWIFT_KW);
const PHP: Rules = Rules {
    line: &["//", "#"],
    ..c_like(PHP_KW)
};
const PROTO: Rules = c_like(PROTO_KW);
const GO: Rules = Rules {
    long: &[("`", "`")],
    ..c_like(GO_KW)
};
const JS: Rules = Rules {
    long: &[("`", "`")],
    ..c_like(JS_KW)
};
// `'` is a lifetime as often as a char literal: only `"` strings.
const RUST: Rules = Rules {
    quotes: b"\"",
    ..c_like(RUST_KW)
};
const CSS: Rules = Rules {
    line: &[],
    keywords: NONE,
    numbers: false,
    ..c_like(NONE)
};
const JSON: Rules = Rules {
    line: &[],
    block: None,
    quotes: b"\"",
    keywords: LITERALS,
    ..c_like(NONE)
};
const GOMOD: Rules = Rules {
    block: None,
    quotes: b"\"",
    numbers: false,
    ..c_like(NONE)
};
const PYTHON: Rules = Rules {
    long: &[("\"\"\"", "\"\"\""), ("'''", "'''")],
    ..hash(PY_KW, false)
};
const RUBY: Rules = hash(RUBY_KW, false);
const SHELL: Rules = hash(SH_KW, true);
const YAML: Rules = hash(LITERALS, true);
const TOML: Rules = Rules {
    long: &[("\"\"\"", "\"\"\""), ("'''", "'''")],
    ..hash(LITERALS, false)
};
const MAKE: Rules = Rules {
    numbers: false,
    ..hash(NONE, true)
};
const DOCKER: Rules = hash(DOCKER_KW, true);
const SQL: Rules = Rules {
    line: &["--"],
    quotes: b"'",
    ..c_like(SQL_KW)
};
const MARKUP: Rules = Rules {
    line: &[],
    block: Some(("<!--", "-->")),
    quotes: b"",
    long: &[],
    hash_after_space: false,
    keywords: NONE,
    numbers: false,
};

fn rules_for(lang: &str) -> Option<&'static Rules> {
    Some(match lang {
        "c" => &C,
        "c#" => &CS,
        "c++" => &CPP,
        "css" => &CSS,
        "dockerfile" => &DOCKER,
        "go" => &GO,
        "go module" => &GOMOD,
        "html" | "xml" => &MARKUP,
        "java" => &JAVA,
        "javascript" | "typescript" => &JS,
        "json" => &JSON,
        "kotlin" => &KOTLIN,
        "makefile" => &MAKE,
        "php" => &PHP,
        "protocol buffer" => &PROTO,
        "python" => &PYTHON,
        "ruby" => &RUBY,
        "rust" => &RUST,
        "scala" => &SCALA,
        "shell" => &SHELL,
        "sql" => &SQL,
        "swift" => &SWIFT,
        "toml" => &TOML,
        "yaml" => &YAML,
        _ => return None,
    })
}

/// What carries from one line to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    /// Inside a block comment that ends with this.
    Block(&'static str),
    /// Inside a multi-line string that ends with this.
    Long(&'static str),
}

/// A lexer for one file, carrying state across its lines.
#[derive(Debug, Clone)]
pub struct Lexer {
    rules: &'static Rules,
    state: State,
}

fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

impl Lexer {
    /// The lexer for `path`'s language, or `None` (plain text).
    pub fn for_path(path: &str) -> Option<Lexer> {
        let lang = LANGS.iter().find(|l| l.matches(path))?;
        Some(Lexer {
            rules: rules_for(lang.name)?,
            state: State::Normal,
        })
    }

    /// Forget the state carried from earlier lines.
    pub fn reset(&mut self) {
        self.state = State::Normal;
    }

    /// The token spans of the next line: sorted, disjoint, non-empty byte
    /// ranges with the constant opening tag of their class (closed by
    /// `</span>`).
    pub fn line(&mut self, s: &str) -> Vec<(usize, usize, &'static str)> {
        let b = s.as_bytes();
        let r = self.rules;
        let mut out = Vec::new();
        let mut i = 0;
        // A construct carried over from the previous line.
        match self.state {
            State::Normal => {}
            State::Block(close) | State::Long(close) => {
                let class = if matches!(self.state, State::Block(_)) {
                    T_COMMENT
                } else {
                    T_STRING
                };
                match find(b, 0, close) {
                    Some(e) => {
                        push(&mut out, 0, e, class);
                        i = e;
                        self.state = State::Normal;
                    }
                    None => {
                        push(&mut out, 0, b.len(), class);
                        return out;
                    }
                }
            }
        }
        while i < b.len() {
            let c = b[i];
            let rest = &b[i..];
            // Line comments.
            if r.line.iter().any(|l| rest.starts_with(l.as_bytes()))
                && !(c == b'#'
                    && r.hash_after_space
                    && i > 0
                    && (word_byte(b[i - 1]) || matches!(b[i - 1], b'$' | b'{' | b'#')))
            {
                push(&mut out, i, b.len(), T_COMMENT);
                return out;
            }
            // Block comments.
            if let Some((open, close)) = r.block
                && rest.starts_with(open.as_bytes())
            {
                match find(b, i + open.len(), close) {
                    Some(e) => {
                        push(&mut out, i, e, T_COMMENT);
                        i = e;
                        continue;
                    }
                    None => {
                        push(&mut out, i, b.len(), T_COMMENT);
                        self.state = State::Block(close);
                        return out;
                    }
                }
            }
            // Multi-line strings.
            if let Some((open, close)) = r.long.iter().find(|(o, _)| rest.starts_with(o.as_bytes()))
            {
                match find(b, i + open.len(), close) {
                    Some(e) => {
                        push(&mut out, i, e, T_STRING);
                        i = e;
                        continue;
                    }
                    None => {
                        push(&mut out, i, b.len(), T_STRING);
                        self.state = State::Long(close);
                        return out;
                    }
                }
            }
            // Single-line strings, with backslash escapes; an open string
            // ends at the end of the line.
            if r.quotes.contains(&c) {
                let mut j = i + 1;
                while j < b.len() && b[j] != c {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let e = (j + 1).min(b.len());
                push(&mut out, i, e, T_STRING);
                i = e;
                continue;
            }
            // Numbers: a digit that does not continue a word.
            if r.numbers && c.is_ascii_digit() && (i == 0 || !word_byte(b[i - 1])) {
                let mut j = i + 1;
                while j < b.len() && (word_byte(b[j]) || b[j] == b'.') {
                    j += 1;
                }
                push(&mut out, i, j, T_NUMBER);
                i = j;
                continue;
            }
            // Words: keywords are coloured, the rest skipped whole.
            if c.is_ascii_alphabetic() || c == b'_' {
                let mut j = i + 1;
                while j < b.len() && word_byte(b[j]) {
                    j += 1;
                }
                if r.keywords.binary_search(&&s[i..j]).is_ok() {
                    push(&mut out, i, j, T_KEYWORD);
                }
                i = j;
                continue;
            }
            i += 1;
        }
        out
    }
}

/// The end of the first `close` at or after `from`.
fn find(b: &[u8], from: usize, close: &str) -> Option<usize> {
    let c = close.as_bytes();
    if from > b.len() {
        return None;
    }
    // `close` is at most three bytes: linear.
    b[from..]
        .windows(c.len())
        .position(|w| w == c)
        .map(|p| from + p + c.len())
}

fn push(out: &mut Vec<(usize, usize, &'static str)>, a: usize, e: usize, class: &'static str) {
    if a < e {
        out.push((a, e, class));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(path: &str, lines: &[&str]) -> Vec<Vec<(String, &'static str)>> {
        let mut lx = Lexer::for_path(path).unwrap();
        lines
            .iter()
            .map(|l| {
                lx.line(l)
                    .into_iter()
                    .map(|(a, b, c)| (l[a..b].to_string(), c))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn keyword_tables_are_sorted() {
        for t in [
            C_KW, CPP_KW, CS_KW, GO_KW, JAVA_KW, JS_KW, KOTLIN_KW, SCALA_KW, SWIFT_KW, RUST_KW,
            PHP_KW, PROTO_KW, PY_KW, RUBY_KW, SH_KW, SQL_KW, DOCKER_KW, LITERALS,
        ] {
            let mut s = t.to_vec();
            s.sort_unstable();
            assert_eq!(s, t);
        }
    }

    #[test]
    fn go_tokens_and_state_across_lines() {
        let t = toks(
            "a/main.go",
            &[
                "func f() int { return 42 } // done",
                "x := \"a\\\"b\" /* open",
                "still */ s := `raw",
                "raw end` + 'c'",
            ],
        );
        assert_eq!(
            t[0],
            vec![
                ("func".into(), T_KEYWORD),
                ("return".into(), T_KEYWORD),
                ("42".into(), T_NUMBER),
                ("// done".into(), T_COMMENT)
            ]
        );
        assert_eq!(
            t[1],
            vec![
                ("\"a\\\"b\"".into(), T_STRING),
                ("/* open".into(), T_COMMENT)
            ]
        );
        assert_eq!(
            t[2],
            vec![("still */".into(), T_COMMENT), ("`raw".into(), T_STRING)]
        );
        assert_eq!(
            t[3],
            vec![("raw end`".into(), T_STRING), ("'c'".into(), T_STRING)]
        );
    }

    #[test]
    fn families() {
        assert!(Lexer::for_path("README.md").is_none());
        assert!(Lexer::for_path("notes.txt").is_none());
        assert!(Lexer::for_path("no_extension").is_none());
        let py = toks("x.py", &["def f(): # c", "s = \"\"\"doc", "end\"\"\" 1"]);
        assert_eq!(py[0][0], ("def".into(), T_KEYWORD));
        assert_eq!(py[0][1], ("# c".into(), T_COMMENT));
        assert_eq!(py[1][0], ("\"\"\"doc".into(), T_STRING));
        assert_eq!(py[2][0], ("end\"\"\"".into(), T_STRING));
        let sh = toks("x.sh", &["echo ${#a} a#b # real"]);
        assert_eq!(sh[0], vec![("# real".into(), T_COMMENT)]);
        let sql = toks("q.sql", &["SELECT 'a--b' -- c"]);
        assert_eq!(sql[0].last().unwrap(), &("-- c".to_string(), T_COMMENT));
        let html = toks("i.html", &["<p>it's</p><!-- c", "--> x"]);
        assert_eq!(html[0], vec![("<!-- c".into(), T_COMMENT)]);
        assert_eq!(html[1], vec![("-->".into(), T_COMMENT)]);
        let rs = toks("l.rs", &["fn f<'a>(x: &'a str) {}"]);
        assert_eq!(
            rs[0],
            vec![("fn".into(), T_KEYWORD)],
            "lifetimes are not strings"
        );
        let js = toks("x.json", &["{\"a\": true, \"b\": 1.5e3}"]);
        assert_eq!(js[0][1], ("true".into(), T_KEYWORD));
        assert_eq!(js[0][3], ("1.5e3".into(), T_NUMBER));
    }

    #[test]
    fn reset_drops_carried_state() {
        let mut lx = Lexer::for_path("a.c").unwrap();
        lx.line("/* open");
        lx.reset();
        assert_eq!(lx.line("int x"), vec![(0, 3, T_KEYWORD)]);
    }

    #[test]
    fn spans_are_sorted_disjoint_and_on_boundaries() {
        let mut lx = Lexer::for_path("a.go").unwrap();
        for l in [
            "é\"ü\\",
            "x/*é",
            "é*/1é",
            "'\u{202E}'",
            "\\",
            "\"",
            "`",
            "0é9",
        ] {
            let sp = lx.line(l);
            let mut at = 0;
            for (a, b, _) in sp {
                assert!(a >= at && a < b && b <= l.len(), "{l:?}");
                assert!(l.is_char_boundary(a) && l.is_char_boundary(b), "{l:?}");
                at = b;
            }
        }
    }
}
