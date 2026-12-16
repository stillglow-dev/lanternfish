//! Claim checks (design `deploy.md` §2.3 steps 5 and 6). Pure: the clock
//! is passed in. Every failure is a [`Reason`]; no claim value is ever put
//! into one.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::Reason;

/// A `require_claims` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Required {
    /// The claim is a string equal to this.
    Equals(String),
    /// The claim is an array containing this string.
    Contains(String),
}

/// The claim rules of one issuer.
#[derive(Debug, Clone)]
pub struct Rules {
    pub issuer: String,
    pub audience: String,
    pub azp_allowlist: Vec<String>,
    pub leeway_s: i64,
    pub max_token_age_s: Option<i64>,
    /// Refuse a token without `iat`: set when `link_claims` are configured,
    /// since link claims are ordered by `iat` (review M1, perm-freshness).
    pub require_iat: bool,
    pub require: BTreeMap<String, Required>,
    pub principal_claim: String,
    pub principal_prefix: String,
    /// `principal_claim_is_stable` is set (to `principal_claim`): the
    /// operator vouches that the claim's values are never renamed or
    /// reused, and [`login_cause`] is not applied (D39).
    pub principal_claim_is_stable: bool,
}

/// Claims whose value is a login or a username at some provider: a
/// principal value equal to one of them (case-insensitively) is a login
/// (D39). `name`, `nickname` and non-standard `username` are deliberately
/// absent: see `docs/status/oidc-identity.md` ("false positives").
pub const LOGIN_CLAIMS: [&str; 5] = ["email", "preferred_username", "upn", "unique_name", "login"];

/// Why a principal value looks like a reusable login (D39). Operator-facing
/// only: the `cause` label of `lf_oidc_reusable_login_total` and of the
/// `oidc_principal_looks_like_login` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LoginCause {
    /// Okta's access-token shape (`uid` and `cid` present) with
    /// `principal_claim = "sub"`: `sub` is then the Okta login.
    OktaSub,
    /// The value equals the token's `email`.
    EqualsEmail,
    /// The value equals the token's `preferred_username`.
    EqualsPreferredUsername,
    /// The value equals the token's `upn`.
    EqualsUpn,
    /// The value equals the token's `unique_name`.
    EqualsUniqueName,
    /// The value equals the token's `login`.
    EqualsLogin,
    /// The value contains `@`.
    ContainsAt,
}

impl LoginCause {
    pub const ALL: [LoginCause; 7] = [
        LoginCause::OktaSub,
        LoginCause::EqualsEmail,
        LoginCause::EqualsPreferredUsername,
        LoginCause::EqualsUpn,
        LoginCause::EqualsUniqueName,
        LoginCause::EqualsLogin,
        LoginCause::ContainsAt,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LoginCause::OktaSub => "okta_sub",
            LoginCause::EqualsEmail => "equals_email",
            LoginCause::EqualsPreferredUsername => "equals_preferred_username",
            LoginCause::EqualsUpn => "equals_upn",
            LoginCause::EqualsUniqueName => "equals_unique_name",
            LoginCause::EqualsLogin => "equals_login",
            LoginCause::ContainsAt => "contains_at",
        }
    }

    pub fn index(self) -> usize {
        LoginCause::ALL.iter().position(|c| *c == self).unwrap_or(0)
    }

    fn equals(claim: &str) -> LoginCause {
        match claim {
            "email" => LoginCause::EqualsEmail,
            "preferred_username" => LoginCause::EqualsPreferredUsername,
            "upn" => LoginCause::EqualsUpn,
            "unique_name" => LoginCause::EqualsUniqueName,
            _ => LoginCause::EqualsLogin,
        }
    }
}

/// Does the principal claim's value look like a reusable login (D39)? The
/// first rule that holds, most specific first:
/// 1. Okta's shape: `principal_claim` is `sub` and the token carries both
///    `uid` and `cid` (an Okta custom authorization server's access token,
///    whose `sub` is the login; the issuer's domain is not looked at, so a
///    custom Okta domain is caught too);
/// 2. the value equals one of [`LOGIN_CLAIMS`] in the same token,
///    case-insensitively (the claim itself excepted);
/// 3. the value contains `@`.
///
/// `None` when the operator set `principal_claim_is_stable`, when the claim
/// is absent or not a string (refused elsewhere), or when no rule holds. A
/// login without `@` that equals no other claim is not detected: the real
/// defence is choosing the provider's immutable claim.
pub fn login_cause(m: &Map<String, Value>, r: &Rules) -> Option<LoginCause> {
    let v = m.get(&r.principal_claim)?.as_str()?;
    // Okta's shape stays refused even with the override (D39 review): its
    // `uid` is always there, and is the immutable id to use instead.
    if r.principal_claim == "sub" && m.contains_key("uid") && m.contains_key("cid") {
        return Some(LoginCause::OktaSub);
    }
    if r.principal_claim_is_stable {
        return None;
    }
    let folded = v.to_lowercase();
    for c in LOGIN_CLAIMS {
        if c == r.principal_claim {
            continue;
        }
        if let Some(Value::String(o)) = m.get(c)
            && o.to_lowercase() == folded
        {
            return Some(LoginCause::equals(c));
        }
    }
    v.contains('@').then_some(LoginCause::ContainsAt)
}

/// What the checks keep from a valid payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// `principal_prefix + claims[principal_claim]`.
    pub principal_id: String,
    /// `exp`, seconds.
    pub exp: f64,
    /// `iat` if present, seconds.
    pub iat: Option<f64>,
}

fn num(m: &Map<String, Value>, k: &str) -> Result<Option<f64>, Reason> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(Some)
            .ok_or(Reason::Claims),
        Some(_) => Err(Reason::Claims),
    }
}

/// The principal-id rule of the config (`valid_principal_id`).
pub fn valid_principal_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Check `m` against `r` at `now` (unix seconds).
pub fn check(m: &Map<String, Value>, r: &Rules, now: f64) -> Result<Checked, Reason> {
    let leeway = r.leeway_s as f64;
    // iss: byte for byte, no normalization.
    match m.get("iss") {
        Some(Value::String(s)) if *s == r.issuer => {}
        _ => return Err(Reason::Claims),
    }
    // aud: a string or an array of strings containing the audience.
    let aud_ok = match m.get("aud") {
        Some(Value::String(s)) => *s == r.audience,
        Some(Value::Array(a)) => {
            let mut found = false;
            for v in a {
                match v {
                    Value::String(s) => found |= *s == r.audience,
                    _ => return Err(Reason::Claims),
                }
            }
            found
        }
        _ => false,
    };
    if !aud_ok {
        return Err(Reason::Claims);
    }
    if !r.azp_allowlist.is_empty() {
        match m.get("azp") {
            Some(Value::String(s)) if r.azp_allowlist.iter().any(|a| a == s) => {}
            _ => return Err(Reason::Claims),
        }
    }
    let exp = num(m, "exp")?.ok_or(Reason::Claims)?;
    if now >= exp + leeway {
        return Err(Reason::Expired);
    }
    if let Some(nbf) = num(m, "nbf")?
        && nbf > now + leeway
    {
        return Err(Reason::NotYetValid);
    }
    let iat = num(m, "iat")?;
    if let Some(iat) = iat {
        if iat > now + leeway {
            return Err(Reason::NotYetValid);
        }
        if let Some(max) = r.max_token_age_s
            && now - iat > max as f64
        {
            return Err(Reason::Expired);
        }
    } else if r.max_token_age_s.is_some() || r.require_iat {
        // An age bound cannot be checked without iat, and link claims
        // cannot be ordered without it: refuse.
        return Err(Reason::Claims);
    }
    for (k, want) in &r.require {
        let ok = match (want, m.get(k)) {
            (Required::Equals(w), Some(Value::String(s))) => s == w,
            (Required::Contains(w), Some(Value::Array(a))) => {
                a.iter().any(|v| v.as_str() == Some(w.as_str()))
            }
            _ => false,
        };
        if !ok {
            return Err(Reason::Claims);
        }
    }
    let sub = match m.get(&r.principal_claim) {
        Some(Value::String(s)) if valid_principal_id(s) => s,
        _ => return Err(Reason::Principal),
    };
    let principal_id = format!("{}{}", r.principal_prefix, sub);
    if !valid_principal_id(&principal_id) {
        return Err(Reason::Principal);
    }
    // Last, so only a token that passed every other check (a signed token
    // the provider issued) can reach this refusal (D39).
    if login_cause(m, r).is_some() {
        return Err(Reason::ReusableLogin);
    }
    Ok(Checked {
        principal_id,
        exp,
        iat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;

    fn rules() -> Rules {
        Rules {
            issuer: "https://idp.example.test/realms/r".into(),
            audience: "lanternfish".into(),
            azp_allowlist: vec![],
            leeway_s: 60,
            max_token_age_s: None,
            require_iat: false,
            require: BTreeMap::new(),
            principal_claim: "sub".into(),
            principal_prefix: "oidc:".into(),
            principal_claim_is_stable: false,
        }
    }

    fn base() -> Value {
        json!({
            "iss": "https://idp.example.test/realms/r",
            "aud": "lanternfish",
            "sub": "u-1",
            "exp": NOW + 300.0,
            "iat": NOW - 10.0,
        })
    }

    fn run(v: Value, r: &Rules) -> Result<Checked, Reason> {
        check(v.as_object().unwrap(), r, NOW)
    }

    fn with(k: &str, v: Value) -> Value {
        let mut b = base();
        b[k] = v;
        b
    }

    fn without(k: &str) -> Value {
        let mut b = base();
        b.as_object_mut().unwrap().remove(k);
        b
    }

    #[test]
    fn accepts_a_valid_payload() {
        let c = run(base(), &rules()).unwrap();
        assert_eq!(c.principal_id, "oidc:u-1");
        assert!(run(with("aud", json!(["x", "lanternfish"])), &rules()).is_ok());
    }

    #[test]
    fn time_bounds_with_leeway() {
        let r = rules();
        // exp = now − leeway − 1: refused; exp = now − leeway + 1: accepted.
        assert_eq!(
            run(with("exp", json!(NOW - 61.0)), &r).unwrap_err(),
            Reason::Expired
        );
        assert_eq!(
            run(with("exp", json!(NOW - 60.0)), &r).unwrap_err(),
            Reason::Expired
        );
        assert!(run(with("exp", json!(NOW - 59.0)), &r).is_ok());
        assert_eq!(
            run(with("nbf", json!(NOW + 61.0)), &r).unwrap_err(),
            Reason::NotYetValid
        );
        assert!(run(with("nbf", json!(NOW + 60.0)), &r).is_ok());
        assert_eq!(
            run(with("iat", json!(NOW + 61.0)), &r).unwrap_err(),
            Reason::NotYetValid
        );
        assert_eq!(run(without("exp"), &r).unwrap_err(), Reason::Claims);
        assert_eq!(
            run(with("exp", json!("9999999999")), &r).unwrap_err(),
            Reason::Claims
        );
        let aged = Rules {
            max_token_age_s: Some(3600),
            ..rules()
        };
        assert_eq!(
            run(with("iat", json!(NOW - 3601.0)), &aged).unwrap_err(),
            Reason::Expired
        );
        assert!(run(with("iat", json!(NOW - 3599.0)), &aged).is_ok());
        assert_eq!(run(without("iat"), &aged).unwrap_err(), Reason::Claims);
    }

    #[test]
    fn issuer_audience_azp() {
        let r = rules();
        for bad in [
            with("iss", json!("https://idp.example.test/realms/r/")),
            with("iss", json!("https://IDP.example.test/realms/r")),
            without("iss"),
            with("aud", json!("lanternfish-x")),
            with("aud", json!(["a", "b"])),
            with("aud", json!(["lanternfish", 7])),
            without("aud"),
        ] {
            assert_eq!(run(bad, &r).unwrap_err(), Reason::Claims);
        }
        let z = Rules {
            azp_allowlist: vec!["agent".into()],
            ..rules()
        };
        assert_eq!(run(base(), &z).unwrap_err(), Reason::Claims);
        assert!(run(with("azp", json!("agent")), &z).is_ok());
        assert_eq!(
            run(with("azp", json!("other")), &z).unwrap_err(),
            Reason::Claims
        );
        // Only `azp` is read. An RFC 9068 access token names its client in
        // `client_id` and may carry no `azp`: with an allowlist it is
        // refused (fail closed), never accepted past the allowlist. Without
        // one, neither claim is checked.
        let rfc9068 = with("client_id", json!("agent"));
        assert_eq!(run(rfc9068.clone(), &z).unwrap_err(), Reason::Claims);
        assert!(run(rfc9068, &r).is_ok());
        // A non-string `azp` is refused too.
        assert_eq!(
            run(with("azp", json!(["agent"])), &z).unwrap_err(),
            Reason::Claims
        );
    }

    #[test]
    fn principal_claim_rules() {
        let r = rules();
        for bad in [
            with("sub", json!("")),
            with("sub", json!("a b")),
            with("sub", json!("a\u{7}")),
            with("sub", json!(12)),
            without("sub"),
            with("sub", json!("x".repeat(255))),
        ] {
            assert_eq!(run(bad, &r).unwrap_err(), Reason::Principal);
        }
        let other = Rules {
            principal_claim: "oid".into(),
            ..rules()
        };
        assert_eq!(
            run(with("oid", json!("o-9")), &other).unwrap().principal_id,
            "oidc:o-9"
        );
    }

    #[test]
    fn require_claims() {
        let mut r = rules();
        r.require
            .insert("groups".into(), Required::Contains("lf-users".into()));
        r.require
            .insert("tenant".into(), Required::Equals("t1".into()));
        assert_eq!(run(base(), &r).unwrap_err(), Reason::Claims);
        let mut ok = base();
        ok["groups"] = json!(["a", "lf-users"]);
        ok["tenant"] = json!("t1");
        assert!(run(ok.clone(), &r).is_ok());
        ok["groups"] = json!("lf-users");
        assert_eq!(run(ok.clone(), &r).unwrap_err(), Reason::Claims);
        ok["groups"] = json!(["lf-users"]);
        ok["tenant"] = json!(["t1"]);
        assert_eq!(run(ok, &r).unwrap_err(), Reason::Claims);
    }

    /// D39: each detection rule, the override, and real provider shapes
    /// that must still pass.
    #[test]
    fn reusable_login_rules() {
        let r = rules();
        let refused = |v: Value, r: &Rules| {
            assert_eq!(run(v.clone(), r).unwrap_err(), Reason::ReusableLogin, "{v}");
            login_cause(v.as_object().unwrap(), r).unwrap()
        };
        // `@` in the value.
        assert_eq!(
            refused(with("sub", json!("alice@example.test")), &r),
            LoginCause::ContainsAt
        );
        // Equal to a login claim, case-insensitively; each claim.
        for (c, cause) in [
            ("email", LoginCause::EqualsEmail),
            ("preferred_username", LoginCause::EqualsPreferredUsername),
            ("upn", LoginCause::EqualsUpn),
            ("unique_name", LoginCause::EqualsUniqueName),
            ("login", LoginCause::EqualsLogin),
        ] {
            let mut v = with("sub", json!("Alice"));
            v[c] = json!("alice");
            assert_eq!(refused(v, &r), cause, "{c}");
        }
        // Okta's shape with the default claim, on a custom domain (the
        // issuer is not looked at): `sub` is the login, even without `@`.
        let okta_iss = "https://login.corp.example.test/oauth2/aus1";
        let okta = Rules {
            issuer: okta_iss.into(),
            ..rules()
        };
        let mut at = base();
        at["iss"] = json!(okta_iss);
        at["sub"] = json!("alice.smith");
        at["uid"] = json!("00u1a2b3c4d5e6f7g8h9");
        at["cid"] = json!("0oa1ui");
        assert_eq!(refused(at.clone(), &okta), LoginCause::OktaSub);
        // The same token with `principal_claim = "uid"` passes.
        let uid = Rules {
            principal_claim: "uid".into(),
            ..okta.clone()
        };
        assert_eq!(
            run(at.clone(), &uid).unwrap().principal_id,
            "oidc:00u1a2b3c4d5e6f7g8h9"
        );
        // A value that only differs from a login claim passes; `uid`
        // alone (no `cid`) is not Okta's shape.
        let mut v = with("email", json!("alice@example.test"));
        v["uid"] = json!("x");
        assert!(run(v, &r).is_ok());
        // The override: every rule but Okta's shape is off, for this
        // claim only. Okta's `sub` stays refused (its `uid` is always there).
        let stable = Rules {
            principal_claim_is_stable: true,
            ..rules()
        };
        assert!(run(with("sub", json!("svc@project.example.test")), &stable).is_ok());
        assert_eq!(
            refused(
                at,
                &Rules {
                    principal_claim_is_stable: true,
                    ..okta
                }
            ),
            LoginCause::OktaSub
        );
        // Real shapes (docs/status): Keycloak (UUID sub, username and
        // e-mail beside it), Dex (opaque base64url sub, e-mail beside it),
        // Entra v2 (`oid` with `upn`-like claims beside it).
        let mut kc = with("sub", json!("3f1c9a52-7d0e-4c1b-9a51-6d2f0e8b4c21"));
        kc["preferred_username"] = json!("alice");
        kc["email"] = json!("alice@example.test");
        assert!(run(kc, &r).is_ok());
        let mut dex = with(
            "sub",
            json!("CiRhMWExYTFhMS0wMDAwLTQwMDAtODAwMC0wMDAwMDAwMDAwMDESBWxvY2Fs"),
        );
        dex["email"] = json!("alice@example.test");
        dex["name"] = json!("alice");
        assert!(run(dex, &r).is_ok());
        let entra = Rules {
            principal_claim: "oid".into(),
            ..rules()
        };
        let mut e = with("oid", json!("9c3d2a5e-1b7f-4e8a-b6d4-2f0e8b4c21aa"));
        e["preferred_username"] = json!("alice@contoso.example");
        e["sub"] = json!("pairwise-AAAAAAAA");
        assert!(run(e, &entra).is_ok());
        // Ordering: the rule is applied last, after the signature-free
        // claim checks; an expired login-shaped token is `expired`.
        let mut old = with("sub", json!("alice@example.test"));
        old["exp"] = json!(NOW - 3600.0);
        assert_eq!(run(old, &r).unwrap_err(), Reason::Expired);
    }
}
