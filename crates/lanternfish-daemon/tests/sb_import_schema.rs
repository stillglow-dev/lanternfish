//! Sourcebot's own validation of the configuration (design `sb-import.md`
//! §3.4, review 5 item B).
//!
//! 1. The constraint table (`src/sbimport/schema_table.rs`) is exactly the
//!    v3 schema of release 6.1.3 kept in `fixtures/sourcebot/schema-v3/`:
//!    every schema object, every checked keyword, every `$ref`.
//! 2. A file the schema rejects is refused whole (exit 1) with the failing
//!    location; one that passes is not refused for it. Each case is one
//!    constraint changed on a valid file.

use std::collections::BTreeMap;

use lanternfish_daemon::sbimport::schema::{self, S, Ty};
use lanternfish_daemon::sbimport::{self, Answers, ErrorKind, Opts};
use serde_json::Value;

const DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/sourcebot/schema-v3"
);
const ANNOT: &[&str] = &[
    "description",
    "examples",
    "default",
    "title",
    "deprecated",
    "$comment",
    "format",
    "$schema",
];
const CHECKED: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "patternProperties",
    "items",
    "minItems",
    "minimum",
    "enum",
    "const",
    "oneOf",
    "anyOf",
    "not",
    "if",
    "then",
    "else",
    "pattern",
    "$ref",
    "definitions",
];

fn esc(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

fn files() -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    for e in std::fs::read_dir(DIR).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "json") {
            let name = p.file_name().unwrap().to_str().unwrap().to_string();
            m.insert(
                name,
                serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap(),
            );
        }
    }
    m
}

/// Every schema object of the fixture, by `file#pointer`.
fn collect(f: &str, ptr: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
    let o = v
        .as_object()
        .unwrap_or_else(|| panic!("{f}#{ptr}: not an object"));
    for k in o.keys() {
        assert!(
            ANNOT.contains(&k.as_str()) || CHECKED.contains(&k.as_str()),
            "{f}#{ptr}: keyword {k} is neither checked nor an annotation"
        );
    }
    out.insert(format!("{f}#{ptr}"), v.clone());
    for k in ["properties", "definitions", "patternProperties"] {
        if let Some(m) = o.get(k).and_then(Value::as_object) {
            for (n, s) in m {
                collect(f, &format!("{ptr}/{k}/{}", esc(n)), s, out);
            }
        }
    }
    for k in ["items", "not", "if", "then", "else"] {
        if let Some(s) = o.get(k) {
            collect(f, &format!("{ptr}/{k}"), s, out);
        }
    }
    for k in ["oneOf", "anyOf"] {
        if let Some(a) = o.get(k).and_then(Value::as_array) {
            for (i, s) in a.iter().enumerate() {
                collect(f, &format!("{ptr}/{k}/{i}"), s, out);
            }
        }
    }
}

fn ty_name(t: Ty) -> &'static str {
    match t {
        Ty::Str => "string",
        Ty::Num => "number",
        Ty::Int => "integer",
        Ty::Bool => "boolean",
        Ty::Obj => "object",
        Ty::Arr => "array",
    }
}

#[test]
fn schema_table_matches_the_fixture() {
    let docs = files();
    assert_eq!(docs.len(), 15, "the fifteen v3 schema files");
    let mut all = BTreeMap::new();
    for (f, v) in &docs {
        collect(f, "", v, &mut all);
    }
    let (t, root) = schema::table();
    assert_eq!(t[root as usize].at, "index.json#");
    assert_eq!(t.len(), all.len(), "one table entry per schema object");
    let at = |i: u16| t[i as usize].at;
    for s in t {
        let S {
            at: here,
            ty,
            props,
            required,
            closed,
            pprops,
            items,
            min_items,
            minimum,
            enumv,
            konst,
            one_of,
            any_of,
            not,
            if_,
            then,
            else_,
            pattern,
            refto,
        } = s;
        let v = all
            .get(*here)
            .unwrap_or_else(|| panic!("{here} not in the fixture"));
        let o = v.as_object().unwrap();
        let (file, _) = here.split_once('#').unwrap();
        assert_eq!(
            ty.map(ty_name),
            o.get("type").and_then(Value::as_str),
            "{here} type"
        );
        let want: Vec<&String> = o
            .get("properties")
            .and_then(Value::as_object)
            .map(|m| m.keys().collect())
            .unwrap_or_default();
        assert_eq!(props.len(), want.len(), "{here} properties");
        for (n, j) in props.iter() {
            assert_eq!(
                at(*j),
                format!("{here}/properties/{}", esc(n)),
                "{here} {n}"
            );
        }
        let req: Vec<&str> = o
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x.as_str().unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(required.to_vec(), req, "{here} required");
        assert_eq!(
            *closed,
            o.get("additionalProperties") == Some(&Value::Bool(false)),
            "{here} additionalProperties"
        );
        let pp: Vec<&String> = o
            .get("patternProperties")
            .and_then(Value::as_object)
            .map(|m| m.keys().collect())
            .unwrap_or_default();
        assert_eq!(pprops.len(), pp.len(), "{here} patternProperties");
        for ((re, j), k) in pprops.iter().zip(pp) {
            assert_eq!(re.source(), k, "{here}");
            assert_eq!(at(*j), format!("{here}/patternProperties/{}", esc(k)));
        }
        let sub = |k: &str, got: &Option<u16>| {
            assert_eq!(
                got.map(at).map(str::to_string),
                o.contains_key(k).then(|| format!("{here}/{k}")),
                "{here} {k}"
            );
        };
        sub("items", items);
        sub("not", not);
        sub("if", if_);
        sub("then", then);
        sub("else", else_);
        assert_eq!(
            *min_items,
            o.get("minItems").and_then(Value::as_u64),
            "{here}"
        );
        assert_eq!(*minimum, o.get("minimum").and_then(Value::as_f64), "{here}");
        let ev: Vec<&str> = o
            .get("enum")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x.as_str().unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(enumv.to_vec(), ev, "{here} enum");
        assert_eq!(
            *konst,
            o.get("const").map(|c| c.as_str().unwrap()),
            "{here}"
        );
        for (k, list) in [("oneOf", one_of), ("anyOf", any_of)] {
            let n = o.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            assert_eq!(list.len(), n, "{here} {k}");
            for (i, j) in list.iter().enumerate() {
                assert_eq!(at(*j), format!("{here}/{k}/{i}"));
            }
        }
        assert_eq!(
            pattern.map(|r| r.source()),
            o.get("pattern").and_then(Value::as_str),
            "{here} pattern"
        );
        let want_ref = o.get("$ref").and_then(Value::as_str).map(|r| {
            let (f, frag) = r.split_once('#').unwrap_or((r, ""));
            let f = f.trim_start_matches("./");
            format!("{}#{frag}", if f.is_empty() { file } else { f })
        });
        assert_eq!(refto.map(at).map(str::to_string), want_ref, "{here} $ref");
    }
}

// ---- 2. the gate --------------------------------------------------------------

fn plan(input: &str) -> Result<sbimport::Plan, sbimport::ImportError> {
    sbimport::plan(
        input.as_bytes(),
        &Answers::default(),
        &Opts::new("/etc/lanternfish/secrets"),
    )
}

/// A valid connection of each kind, and single-constraint mutations that
/// Sourcebot's ajv rejects (exit 1, location named) or accepts.
#[test]
fn schema_invalid_files_are_refused_whole() {
    let valid = [
        r#"{"type": "github", "token": {"env": "T"}, "orgs": ["acme"]}"#,
        r#"{"type": "gitlab", "url": "https://gl.example.test", "groups": ["g"]}"#,
        r#"{"type": "gitea", "url": "https://tea.example.test", "orgs": ["o"]}"#,
        r#"{"type": "gerrit", "url": "https://review.example.test", "projects": ["p"]}"#,
        r#"{"type": "bitbucket", "deploymentType": "cloud", "workspaces": ["w"]}"#,
        r#"{"type": "bitbucket", "deploymentType": "server", "url": "https://bb.example.test", "projects": ["P"]}"#,
        r#"{"type": "azuredevops", "deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["o"]}"#,
        r#"{"type": "git", "url": "https://git.example.test/a/b.git"}"#,
    ];
    for c in valid {
        let r = plan(&format!(r#"{{"connections": {{"c": {c}}}}}"#));
        assert!(r.is_ok(), "{c}: {:?}", r.err());
    }
    // (connection body, failing location under /connections/c, constraint)
    let bad = [
        (
            r#"{"type": "github", "orgs": ["acme"], "topics": []}"#,
            "/topics",
            "minItems 1",
        ),
        (
            r#"{"type": "github", "orgs": ["acme", 1]}"#,
            "/orgs/1",
            "items type string",
        ),
        (
            r#"{"type": "github", "orgs": "acme"}"#,
            "/orgs",
            "type array",
        ),
        (
            r#"{"type": "github", "orgs": ["a b"]}"#,
            "/orgs/0",
            "pattern",
        ),
        (
            r#"{"type": "github", "repos": ["acme"]}"#,
            "/repos/0",
            "pattern",
        ),
        (
            r#"{"type": "github", "token": "ghp_x", "orgs": ["acme"]}"#,
            "/token",
            "Token anyOf",
        ),
        (
            r#"{"type": "github", "orgs": ["acme"], "newKey": 1}"#,
            "/newKey",
            "additionalProperties",
        ),
        (
            r#"{"type": "github", "orgs": ["acme"], "revisions": {"branches": [1]}}"#,
            "/revisions/branches/0",
            "items type string",
        ),
        (
            r#"{"type": "gerrit", "projects": ["p"]}"#,
            "",
            "required url",
        ),
        (
            r#"{"type": "gerrit", "url": "ftp://r.example.test"}"#,
            "/url",
            "pattern",
        ),
        (
            r#"{"type": "bitbucket", "workspaces": ["w"]}"#,
            "",
            "if/then required url",
        ),
        (
            r#"{"type": "bitbucket", "deploymentType": "dc", "url": "https://b.example.test"}"#,
            "/deploymentType",
            "enum",
        ),
        (
            r#"{"type": "azuredevops", "deploymentType": "cloud", "orgs": ["o"]}"#,
            "",
            "if/else required token",
        ),
        (
            r#"{"type": "git", "url": "file://u@h/srv/a"}"#,
            "/url",
            "pattern",
        ),
        (
            r#"{"type": "svn", "url": "https://x.example.test"}"#,
            "/type",
            "oneOf",
        ),
    ];
    for (c, at, why) in bad {
        let e = plan(&format!(r#"{{"connections": {{"c": {c}}}}}"#)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Schema, "{c} ({why})");
        let want = format!("the value at /connections/c{at} ");
        assert!(e.to_string().starts_with(&want), "{c} ({why}): {e}");
    }
    // Outside the connections.
    for (doc, at) in [
        (
            r#"{"settings": {"maxFileSize": 0}}"#,
            "/settings/maxFileSize",
        ),
        (
            r#"{"environmentOverrides": {"CONFIG_PATH": {"type": "string", "value": "x"}}}"#,
            "/environmentOverrides",
        ),
        (
            r#"{"connections": {"a.b": {"type": "git", "url": "https://g.example.test/a"}}}"#,
            "/connections/a.b",
        ),
        (r#"{"newTop": 1}"#, "/newTop"),
    ] {
        match plan(doc) {
            Err(e) => {
                assert!(
                    matches!(e.kind(), ErrorKind::Schema | ErrorKind::Shape),
                    "{doc}: {e}"
                );
                if e.kind() == ErrorKind::Schema {
                    assert!(
                        e.to_string().contains(&format!("the value at {at} ")),
                        "{doc}: {e}"
                    );
                }
            }
            Ok(_) => panic!("{doc}: accepted"),
        }
    }
    // exclude.topics has no minItems: an empty list passes the schema.
    let r = plan(
        r#"{"connections": {"c": {"type": "github", "orgs": ["acme"], "exclude": {"topics": []}}}}"#,
    );
    assert!(
        !matches!(r, Err(ref e) if e.kind() == ErrorKind::Schema),
        "{:?}",
        r.err()
    );
    // A schema-valid empty string is not a schema refusal (its scope is
    // decided by the source-failure rule, design §3.5).
    let r = plan(
        r#"{"connections": {"c": {"type": "gerrit", "url": "https://r.example.test", "projects": [""]}}}"#,
    );
    assert!(
        !matches!(r, Err(ref e) if e.kind() == ErrorKind::Schema),
        "{:?}",
        r.err()
    );
}
