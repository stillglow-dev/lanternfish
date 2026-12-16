//! Typed reading of the parsed input by hand (design `sb-import.md` §2.3,
//! §8.4). No `serde` derive touches input types, so no serde error text
//! can carry an input value; every message is fixed text plus a sanitised
//! JSON pointer. [`Node`] holds raw input; its `Debug` prints the pointer only.

use serde_json::{Map, Value};

/// A key is printed in a pointer only if it matches
/// `^[A-Za-z0-9_.-]{1,64}$`; otherwise as `<key #n>` (§8.4).
pub fn key_seg(key: &str, ordinal: usize) -> String {
    if safe_key(key) {
        key.to_string()
    } else {
        format!("<key #{ordinal}>")
    }
}

/// Whether a key may be echoed in a pointer.
pub fn safe_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A connection name of the source schema: `^[a-zA-Z0-9_-]{1,128}$`
/// (§5.1.1). Only names that pass are echoed.
pub fn valid_conn_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A short value that may be echoed in report text: `[A-Za-z0-9._/-]`,
/// 1..=200 bytes. Used for selection items named in a refusal.
pub fn echo_safe(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// One value of the input and its pointer.
#[derive(Clone)]
pub struct Node<'a> {
    pub v: &'a Value,
    pub ptr: String,
}

/// Prints the pointer only: the value is raw input and may hold a secret.
impl std::fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("ptr", &self.ptr)
            .finish_non_exhaustive()
    }
}

impl<'a> Node<'a> {
    pub fn root(v: &'a Value) -> Self {
        Node {
            v,
            ptr: String::new(),
        }
    }

    pub fn obj(&self) -> Option<&'a Map<String, Value>> {
        self.v.as_object()
    }

    /// A child by a fixed key of the importer's own code (so the key is
    /// safe to print).
    pub fn get(&self, key: &'static str) -> Option<Node<'a>> {
        self.obj()?.get(key).map(|v| Node {
            v,
            ptr: format!("{}/{key}", self.ptr),
        })
    }

    pub fn str(&self) -> Option<&'a str> {
        self.v.as_str()
    }

    pub fn bool(&self) -> Option<bool> {
        self.v.as_bool()
    }

    pub fn is_null(&self) -> bool {
        self.v.is_null()
    }

    /// The elements of an array, each with its pointer.
    pub fn arr(&self) -> Option<Vec<Node<'a>>> {
        Some(
            self.v
                .as_array()?
                .iter()
                .enumerate()
                .map(|(i, v)| Node {
                    v,
                    ptr: format!("{}/{i}", self.ptr),
                })
                .collect(),
        )
    }

    /// The entries of an object in key order, with sanitised pointers.
    /// The raw key is returned for the caller to validate before any use.
    pub fn entries(&self) -> Vec<(usize, &'a str, Node<'a>)> {
        let Some(m) = self.obj() else {
            return Vec::new();
        };
        m.iter()
            .enumerate()
            .map(|(i, (k, v))| {
                (
                    i + 1,
                    k.as_str(),
                    Node {
                        v,
                        ptr: format!("{}/{}", self.ptr, key_seg(k, i + 1)),
                    },
                )
            })
            .collect()
    }

    /// Pointers of the keys of this object that are not in `allowed`.
    pub fn unknown_keys(&self, allowed: &[&str]) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter(|(_, k, _)| !allowed.contains(k))
            .map(|(_, _, n)| n.ptr)
            .collect()
    }

    /// Every string under this node (depth-bounded by the reader), with
    /// its pointer. Object keys are not values and are not returned.
    pub fn strings(&self) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let mut stack = vec![self.clone()];
        while let Some(n) = stack.pop() {
            match n.v {
                Value::String(_) => out.push(n),
                Value::Array(_) => stack.extend(n.arr().unwrap_or_default()),
                Value::Object(_) => stack.extend(n.entries().into_iter().map(|e| e.2)),
                _ => {}
            }
        }
        out.sort_by(|a, b| a.ptr.cmp(&b.ptr));
        out
    }
}

/// The shape of a Token value (§8.2, S9).
#[derive(Debug)]
pub enum TokenShape {
    /// `{ "env": NAME }`; the name when it may be echoed.
    Env(Option<String>),
    /// `{ "googleCloudSecret": RESOURCE }`; the resource name when it may
    /// be echoed.
    Gcp(Option<String>),
    /// Anything else: a plain string (an inline secret) or an unknown form.
    Inline,
}

/// Well-known credential prefixes (GitHub, GitLab, Slack).
const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "gldt-",
    "glrt-",
    "xoxb-",
    "xoxp-",
];

/// Whether a value given where a *name* belongs looks like a credential
/// itself: a well-known token prefix, or a run of 20 or more letters and
/// digits that holds a digit or mixes letter case. Such a value is never
/// echoed and is reported as an inline credential by location.
pub fn token_like(s: &str) -> bool {
    if TOKEN_PREFIXES.iter().any(|p| s.contains(p)) {
        return true;
    }
    s.split(|c: char| !c.is_ascii_alphanumeric()).any(|run| {
        run.len() >= 20
            && (run.bytes().any(|b| b.is_ascii_digit())
                || (run.bytes().any(|b| b.is_ascii_lowercase())
                    && run.bytes().any(|b| b.is_ascii_uppercase())))
    })
}

/// An environment variable name that may be echoed: the conventional
/// `^[A-Z_][A-Z0-9_]{0,127}$` and not [`token_like`].
fn env_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !token_like(s)
}

fn gcp_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && s.starts_with("projects/")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
        && !token_like(s)
}

/// Read a Token value without reading any secret. A reference whose name
/// looks like a credential value ([`token_like`]) is treated as an inline
/// credential: it was likely pasted where the name belongs.
pub fn token_shape(n: &Node<'_>) -> TokenShape {
    let Some(m) = n.obj() else {
        return TokenShape::Inline;
    };
    if m.len() != 1 {
        return TokenShape::Inline;
    }
    if let Some(v) = m.get("env") {
        return match v.as_str() {
            Some(s) if token_like(s) => TokenShape::Inline,
            Some(s) => TokenShape::Env(env_name_ok(s).then(|| s.to_string())),
            None => TokenShape::Inline,
        };
    }
    if let Some(v) = m.get("googleCloudSecret") {
        return match v.as_str() {
            Some(s) if token_like(s) => TokenShape::Inline,
            Some(s) => TokenShape::Gcp(gcp_name_ok(s).then(|| s.to_string())),
            None => TokenShape::Inline,
        };
    }
    TokenShape::Inline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_are_sanitised() {
        assert_eq!(key_seg("orgs", 1), "orgs");
        assert_eq!(key_seg("a\u{1b}[31m", 2), "<key #2>");
        assert_eq!(key_seg("with space", 3), "<key #3>");
        assert_eq!(key_seg(&"x".repeat(65), 4), "<key #4>");
        assert!(valid_conn_name("my-conn_1"));
        for bad in ["", "a b", "a]", "a\nb", "a.b", &"x".repeat(129)] {
            assert!(!valid_conn_name(bad), "{bad:?}");
        }
        let v: Value = serde_json::json!({"ok": 1, "bad key": 2});
        let ks: Vec<String> = Node::root(&v)
            .entries()
            .into_iter()
            .map(|e| e.2.ptr)
            .collect();
        assert_eq!(ks, vec!["/<key #1>", "/ok"]);
    }

    #[test]
    fn token_shapes() {
        let t = |j: Value| match token_shape(&Node::root(&j)) {
            TokenShape::Env(n) => format!("env {n:?}"),
            TokenShape::Gcp(n) => format!("gcp {n:?}"),
            TokenShape::Inline => "inline".into(),
        };
        assert_eq!(
            t(serde_json::json!({"env": "GH_TOKEN"})),
            "env Some(\"GH_TOKEN\")"
        );
        assert_eq!(t(serde_json::json!({"env": "x\u{1b}"})), "env None");
        assert_eq!(
            t(serde_json::json!({"googleCloudSecret": "projects/p/secrets/s/versions/1"})),
            "gcp Some(\"projects/p/secrets/s/versions/1\")"
        );
        assert_eq!(t(serde_json::json!("ghp_inline")), "inline");
        assert_eq!(t(serde_json::json!({"env": "A", "x": 1})), "inline");
        // A credential pasted where the variable or secret name belongs is
        // an inline credential, never echoed as a name.
        for pasted in [
            "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            "AKIAIOSFODNN7EXAMPLE",
            "glpat-abcdefghij0123456789",
        ] {
            assert_eq!(t(serde_json::json!({"env": pasted})), "inline", "{pasted}");
            assert_eq!(
                t(serde_json::json!({"googleCloudSecret": format!("projects/p/secrets/{pasted}")})),
                "inline",
                "{pasted}"
            );
        }
        // Lowercase or mixed names are not echoed (an unusual name may be
        // a value), conventional ones are.
        assert_eq!(t(serde_json::json!({"env": "gh_token"})), "env None");
        assert_eq!(
            t(serde_json::json!({"env": "GITLAB_TOKEN_2"})),
            "env Some(\"GITLAB_TOKEN_2\")"
        );
        assert_eq!(
            t(
                serde_json::json!({"googleCloudSecret": "projects/my-proj-123456/secrets/gh-token/versions/latest"})
            ),
            "gcp Some(\"projects/my-proj-123456/secrets/gh-token/versions/latest\")"
        );
    }
}
