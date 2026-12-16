//! A JSON reader that refuses duplicate member names at every depth
//! (design `deploy.md` §2.3): `serde_json::Value` keeps the last of two
//! `"alg"` members, which lets two parsers of one token disagree.
//!
//! Errors carry no input text: serde's messages can quote token values,
//! and token values never reach a log.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Strict;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Strict, E> {
        Ok(Strict(Value::Bool(v)))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Strict, E> {
        Ok(Strict(Value::from(v)))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Strict, E> {
        Ok(Strict(Value::from(v)))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Strict, E> {
        serde_json::Number::from_f64(v)
            .map(|n| Strict(Value::Number(n)))
            .ok_or_else(|| E::custom("number"))
    }
    fn visit_str<E>(self, v: &str) -> Result<Strict, E> {
        Ok(Strict(Value::String(v.to_string())))
    }
    fn visit_string<E>(self, v: String) -> Result<Strict, E> {
        Ok(Strict(Value::String(v)))
    }
    fn visit_unit<E>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_none<E>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
        let mut v = Vec::new();
        while let Some(Strict(x)) = a.next_element()? {
            v.push(x);
        }
        Ok(Strict(Value::Array(v)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
        let mut m = Map::new();
        while let Some(k) = a.next_key::<String>()? {
            let Strict(v) = a.next_value()?;
            if m.insert(k, v).is_some() {
                return Err(de::Error::custom("duplicate member"));
            }
        }
        Ok(Strict(Value::Object(m)))
    }
}

/// Parse `b` (at most `max` bytes) as one JSON **object** with no
/// duplicate member names anywhere. `None` on any error.
pub fn object(b: &[u8], max: usize) -> Option<Map<String, Value>> {
    if b.len() > max {
        return None;
    }
    match serde_json::from_slice::<Strict>(b).ok()?.0 {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_duplicates_at_any_depth() {
        assert!(object(br#"{"a":1,"b":{"c":[1,{"d":2}]}}"#, 1024).is_some());
        assert!(object(br#"{"alg":"RS256","alg":"none"}"#, 1024).is_none());
        assert!(object(br#"{"a":{"x":1,"x":2}}"#, 1024).is_none());
        assert!(object(br#"{"a":[{"x":1,"x":1}]}"#, 1024).is_none());
        // Escapes are compared after decoding: "alg" is "alg".
        assert!(object(br#"{"alg":"a","alg":"b"}"#, 1024).is_none());
    }

    #[test]
    fn objects_only_and_capped() {
        assert!(object(b"[1]", 1024).is_none());
        assert!(object(b"\"x\"", 1024).is_none());
        assert!(object(b"{} x", 1024).is_none());
        assert!(object(br#"{"a":1}"#, 6).is_none());
        assert!(object(br#"{"a":1}"#, 7).is_some());
    }
}
