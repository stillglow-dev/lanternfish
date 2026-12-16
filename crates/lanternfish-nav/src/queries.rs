//! Per-grammar tables: the tree-sitter language, the definition query
//! (stock `TAGS_QUERY` plus our supplement, design §4.2), and the comment,
//! string and interpolation node kinds.
//!
//! Only `@definition.<kind>` captures and their `@name` are used. Every
//! other capture (`@reference.*`, `@doc`, `@local.scope`, ...) is ignored,
//! and so is every general predicate (`#strip!`, `#set-adjacent!`,
//! `#select-adjacent!`): those are directives only `tree-sitter-tags`
//! interprets. Text predicates (`#eq?`, `#not-eq?`, `#match?`,
//! `#not-match?`, `#any-of?`) are applied by the `QueryCursor` itself.

use std::sync::OnceLock;

use anyhow::{Result, anyhow, bail};
use tree_sitter::{Language, Query};

use crate::lang::Grammar;
use crate::record::DefKind;

/// The general predicates the stock queries carry that this runner ignores
/// on purpose. A query with any other general predicate is refused at
/// compile time (a test guards it): a new directive could be a filter
/// (`#is-not? local`) we would otherwise drop silently.
pub const IGNORED_DIRECTIVES: &[&str] = &["strip!", "set-adjacent!", "select-adjacent!"];

/// Exact versions of the grammar crates and of tree-sitter, hashed into the
/// nav scheme. Cargo exposes no dependency versions at compile time, so
/// they are written here; a test checks them against the workspace
/// `Cargo.lock`.
pub const CRATE_VERSIONS: &[(&str, &str)] = &[
    ("tree-sitter", "0.27.2"),
    ("tree-sitter-c", "0.24.2"),
    ("tree-sitter-cpp", "0.23.4"),
    ("tree-sitter-go", "0.25.0"),
    ("tree-sitter-java", "0.23.5"),
    ("tree-sitter-javascript", "0.25.0"),
    ("tree-sitter-python", "0.25.0"),
    ("tree-sitter-rust", "0.24.2"),
    ("tree-sitter-typescript", "0.23.2"),
];

/// The static description of one grammar.
#[derive(Debug)]
pub struct Spec {
    pub grammar: Grammar,
    /// Stock query texts, in order (TypeScript and TSX: the JavaScript tags
    /// query, then the TypeScript one).
    pub stock: &'static [&'static str],
    /// `queries/<grammar>/defs.scm` (TSX shares TypeScript's).
    pub supplement: &'static str,
    /// The crate's `node-types.json`.
    pub node_types: &'static str,
    /// Comment nodes: one span each, not descended into.
    pub comment_kinds: &'static [&'static str],
    /// String nodes: one span each minus their direct interpolation
    /// children, then descended into (so strings nested in an
    /// interpolation get their own spans).
    pub string_kinds: &'static [&'static str],
    /// Code inside a string (`${...}`, f-string `{...}`).
    pub interpolation_kinds: &'static [&'static str],
}

const RUST_SUPP: &str = include_str!("../queries/rust/defs.scm");
const GO_SUPP: &str = include_str!("../queries/go/defs.scm");
const JAVA_SUPP: &str = include_str!("../queries/java/defs.scm");
const JS_SUPP: &str = include_str!("../queries/javascript/defs.scm");
const TS_SUPP: &str = include_str!("../queries/typescript/defs.scm");
const PY_SUPP: &str = include_str!("../queries/python/defs.scm");
const C_SUPP: &str = include_str!("../queries/c/defs.scm");
const CPP_SUPP: &str = include_str!("../queries/cpp/defs.scm");

const JS_STOCK: &[&str] = &[tree_sitter_javascript::TAGS_QUERY];
const TS_STOCK: &[&str] = &[
    tree_sitter_javascript::TAGS_QUERY,
    tree_sitter_typescript::TAGS_QUERY,
];

const C_COMMENTS: &[&str] = &["comment"];
const C_STRINGS: &[&str] = &["string_literal", "char_literal", "system_lib_string"];
const JS_COMMENTS: &[&str] = &["comment", "html_comment"];
const JS_STRINGS: &[&str] = &["string", "template_string"];
const JS_INTERP: &[&str] = &["template_substitution"];

/// The spec of a grammar.
pub fn spec(g: Grammar) -> &'static Spec {
    const SPECS: [Spec; 9] = [
        Spec {
            grammar: Grammar::Rust,
            stock: &[tree_sitter_rust::TAGS_QUERY],
            supplement: RUST_SUPP,
            node_types: tree_sitter_rust::NODE_TYPES,
            comment_kinds: &["line_comment", "block_comment"],
            string_kinds: &["string_literal", "raw_string_literal", "char_literal"],
            interpolation_kinds: &[],
        },
        Spec {
            grammar: Grammar::Go,
            stock: &[tree_sitter_go::TAGS_QUERY],
            supplement: GO_SUPP,
            node_types: tree_sitter_go::NODE_TYPES,
            comment_kinds: &["comment"],
            string_kinds: &[
                "interpreted_string_literal",
                "raw_string_literal",
                "rune_literal",
            ],
            interpolation_kinds: &[],
        },
        Spec {
            grammar: Grammar::Java,
            stock: &[tree_sitter_java::TAGS_QUERY],
            supplement: JAVA_SUPP,
            node_types: tree_sitter_java::NODE_TYPES,
            comment_kinds: &["line_comment", "block_comment"],
            string_kinds: &["string_literal", "character_literal"],
            interpolation_kinds: &["string_interpolation"],
        },
        Spec {
            grammar: Grammar::JavaScript,
            stock: JS_STOCK,
            supplement: JS_SUPP,
            node_types: tree_sitter_javascript::NODE_TYPES,
            comment_kinds: JS_COMMENTS,
            string_kinds: JS_STRINGS,
            interpolation_kinds: JS_INTERP,
        },
        Spec {
            grammar: Grammar::TypeScript,
            stock: TS_STOCK,
            supplement: TS_SUPP,
            node_types: tree_sitter_typescript::TYPESCRIPT_NODE_TYPES,
            comment_kinds: JS_COMMENTS,
            string_kinds: JS_STRINGS,
            interpolation_kinds: JS_INTERP,
        },
        Spec {
            grammar: Grammar::Tsx,
            stock: TS_STOCK,
            supplement: TS_SUPP,
            node_types: tree_sitter_typescript::TSX_NODE_TYPES,
            comment_kinds: JS_COMMENTS,
            string_kinds: JS_STRINGS,
            interpolation_kinds: JS_INTERP,
        },
        Spec {
            grammar: Grammar::Python,
            stock: &[tree_sitter_python::TAGS_QUERY],
            supplement: PY_SUPP,
            node_types: tree_sitter_python::NODE_TYPES,
            comment_kinds: &["comment"],
            string_kinds: &["string"],
            interpolation_kinds: &["interpolation"],
        },
        Spec {
            grammar: Grammar::C,
            stock: &[tree_sitter_c::TAGS_QUERY],
            supplement: C_SUPP,
            node_types: tree_sitter_c::NODE_TYPES,
            comment_kinds: C_COMMENTS,
            string_kinds: C_STRINGS,
            interpolation_kinds: &[],
        },
        Spec {
            grammar: Grammar::Cpp,
            stock: &[tree_sitter_cpp::TAGS_QUERY],
            supplement: CPP_SUPP,
            node_types: tree_sitter_cpp::NODE_TYPES,
            comment_kinds: C_COMMENTS,
            string_kinds: &[
                "string_literal",
                "char_literal",
                "system_lib_string",
                "raw_string_literal",
            ],
            interpolation_kinds: &[],
        },
    ];
    &SPECS[g.code() as usize - 1]
}

/// The tree-sitter language of a grammar.
pub fn language(g: Grammar) -> Language {
    match g {
        Grammar::Rust => tree_sitter_rust::LANGUAGE.into(),
        Grammar::Go => tree_sitter_go::LANGUAGE.into(),
        Grammar::Java => tree_sitter_java::LANGUAGE.into(),
        Grammar::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Grammar::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Grammar::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Grammar::Python => tree_sitter_python::LANGUAGE.into(),
        Grammar::C => tree_sitter_c::LANGUAGE.into(),
        Grammar::Cpp => tree_sitter_cpp::LANGUAGE.into(),
    }
}

/// The full definition query text: the stock queries, then the supplement.
/// Pattern order is the tie-break when two patterns capture the same name
/// range (the earliest wins), so stock kinds take precedence.
pub fn query_source(g: Grammar, with_supplement: bool) -> String {
    let s = spec(g);
    let mut src = s.stock.join("\n");
    if with_supplement {
        src.push('\n');
        src.push_str(s.supplement);
    }
    src
}

/// A compiled definition query and what the runner needs from it.
#[derive(Debug)]
pub struct DefQuery {
    pub query: Query,
    /// Per capture index: the kind if it is a `definition.<kind>` capture.
    pub role_kind: Vec<Option<DefKind>>,
    /// The `name` capture index.
    pub name_capture: u32,
}

/// Compile a query text for a grammar, checking every rule above.
pub fn compile(g: Grammar, src: &str) -> Result<DefQuery> {
    let query = Query::new(&language(g), src).map_err(|e| anyhow!("{g} query: {e}"))?;
    let mut role_kind = Vec::with_capacity(query.capture_names().len());
    for name in query.capture_names() {
        let kind = match name.strip_prefix("definition.") {
            Some(k) => Some(
                DefKind::from_name(k).ok_or_else(|| anyhow!("{g} query: unknown kind {name}"))?,
            ),
            None => None,
        };
        role_kind.push(kind);
    }
    let name_capture = query
        .capture_index_for_name("name")
        .ok_or_else(|| anyhow!("{g} query: no @name capture"))?;
    for i in 0..query.pattern_count() {
        for p in query.general_predicates(i) {
            if !IGNORED_DIRECTIVES.contains(&p.operator.as_ref()) {
                bail!("{g} query: unexpected directive #{}", p.operator);
            }
        }
        if !query.property_predicates(i).is_empty() || !query.property_settings(i).is_empty() {
            bail!("{g} query: property predicates or settings are not supported");
        }
    }
    Ok(DefQuery {
        query,
        role_kind,
        name_capture,
    })
}

/// The compiled definition query of a grammar (stock plus supplement),
/// compiled once per process. `Err` turns the grammar off for this binary
/// (`GrammarUnavailable`); a test asserts it never happens for the pins.
pub fn def_query(g: Grammar) -> Result<&'static DefQuery, &'static str> {
    static CACHE: [OnceLock<Result<DefQuery, String>>; 9] = [const { OnceLock::new() }; 9];
    CACHE[g.code() as usize - 1]
        .get_or_init(|| compile(g, &query_source(g, true)).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_table_is_indexed_by_code() {
        for g in Grammar::ALL {
            assert_eq!(spec(g).grammar, g);
        }
    }

    /// Every concatenated query compiles against its grammar, including the
    /// JavaScript tags patterns against both TypeScript grammars (never
    /// probed before this slice).
    #[test]
    fn every_query_compiles() {
        for g in Grammar::ALL {
            compile(g, &query_source(g, false)).unwrap();
            let q = def_query(g).unwrap();
            assert!(q.role_kind.iter().any(Option::is_some), "{g}");
        }
    }

    /// The ignored-directive guard: only the three known directives appear
    /// in the stock queries, and any other general predicate is refused.
    #[test]
    fn only_known_directives_are_ignored() {
        let mut seen = std::collections::BTreeSet::new();
        for g in Grammar::ALL {
            let q = &def_query(g).unwrap().query;
            for i in 0..q.pattern_count() {
                for p in q.general_predicates(i) {
                    seen.insert(p.operator.to_string());
                }
            }
        }
        let expected: std::collections::BTreeSet<String> =
            IGNORED_DIRECTIVES.iter().map(|s| s.to_string()).collect();
        assert_eq!(seen, expected);
        let err = compile(
            Grammar::Rust,
            "((function_item name: (identifier) @name) @definition.function (#is-not? local))",
        )
        .unwrap_err();
        assert!(format!("{err}").contains("not supported"), "{err}");
        let err = compile(
            Grammar::Rust,
            "((function_item name: (identifier) @name) @definition.function (#frobnicate! @name))",
        )
        .unwrap_err();
        assert!(format!("{err}").contains("unexpected directive"), "{err}");
        let err = compile(
            Grammar::Rust,
            "(function_item name: (identifier) @name) @definition.lambda",
        )
        .unwrap_err();
        assert!(format!("{err}").contains("unknown kind"), "{err}");
    }

    /// ABI 13-15 for every pinned grammar (design F9, F17).
    #[test]
    fn abi_versions_are_loadable() {
        let mut got = Vec::new();
        for g in Grammar::ALL {
            let abi = language(g).abi_version();
            assert!(
                (tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION)
                    .contains(&abi),
                "{g} abi {abi}"
            );
            tree_sitter::Parser::new()
                .set_language(&language(g))
                .unwrap();
            got.push((g.name(), abi));
        }
        // The probe's values (design F17): a grammar bump shows up here.
        assert_eq!(
            got,
            [
                ("rust", 15),
                ("go", 15),
                ("java", 14),
                ("javascript", 15),
                ("typescript", 14),
                ("tsx", 14),
                ("python", 15),
                ("c", 15),
                ("cpp", 14),
            ]
        );
    }

    /// Every comment, string and interpolation kind is a named node of the
    /// grammar, in the language table and in the crate's NODE_TYPES.
    #[test]
    fn kind_lists_exist_in_node_types() {
        for g in Grammar::ALL {
            let s = spec(g);
            let lang = language(g);
            for k in s
                .comment_kinds
                .iter()
                .chain(s.string_kinds)
                .chain(s.interpolation_kinds)
            {
                assert_ne!(
                    lang.id_for_node_kind(k, true),
                    0,
                    "{g}: {k} not a named kind"
                );
                let needle = format!("\"type\": \"{k}\"");
                assert!(s.node_types.contains(&needle), "{g}: {k} not in NODE_TYPES");
            }
        }
    }

    /// The hard-coded versions match the workspace lock.
    #[test]
    fn crate_versions_match_cargo_lock() {
        let lock = include_str!("../../../Cargo.lock");
        for (name, version) in CRATE_VERSIONS {
            let entry = format!("name = \"{name}\"\nversion = \"{version}\"\n");
            assert!(lock.contains(&entry), "{name} {version} not in Cargo.lock");
        }
    }
}
