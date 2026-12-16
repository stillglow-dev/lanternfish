//! The Azure DevOps permission evaluator (design §20.4, slice A3). Pure:
//! no I/O, no clock.
//!
//! Rules, from the security docs [AD16], [AD19]:
//! - **Per identity, per token**: walk from the token up its ancestors
//!   (`/`-separated in the Git Repositories namespace). The nearest
//!   explicit Allow or Deny wins; within one ACE a Deny bit beats an Allow
//!   bit. An ACL with `inheritPermissions = false` still applies its own
//!   ACEs, and the walk stops above it. Nothing found is "not set".
//! - **Across the identities of one account** (the account and every group
//!   it is in, transitively): any Deny means denied; otherwise any Allow
//!   means allowed; otherwise not set, which is denied.
//! - **Unknown membership**: a group whose membership is not complete (an
//!   Entra or AD group, an unresolvable descriptor, a nesting the expansion
//!   did not close) may contain any account. If that group's own result on
//!   the token is Deny, no account can be proven Allow there:
//!   [`Decision::Unknown`], never a grant. If its result is Allow, only
//!   its known members get it (an under-grant, disclosed by the caller).
//!
//! Descriptors and tokens are compared case-insensitively ([`canon`]):
//! GUIDs and hex arrive in either case.

use std::collections::{BTreeMap, BTreeSet};

/// Canonical form of a token or descriptor (lowercase ASCII).
pub fn canon(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// One identity's result on one token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tri {
    Allow,
    Deny,
    NotSet,
}

/// An account's combined result on one token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Denied, or not set (both mean no read).
    Deny,
    /// A group of unknown membership is denied here: no account can be
    /// proven Allow, so none is granted.
    Unknown,
}

/// One access control entry (bits only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ace {
    pub allow: i64,
    pub deny: i64,
}

/// One access control list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Acl {
    pub inherit: bool,
    /// Canonical descriptor → entry.
    pub aces: BTreeMap<String, Ace>,
}

/// ACLs of one namespace, keyed by canonical token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AclSet {
    pub acls: BTreeMap<String, Acl>,
}

/// The token and its ancestors, nearest first: `a/b/c`, `a/b`, `a`.
pub fn chain(token: &str) -> Vec<String> {
    let t = canon(token);
    let mut out = vec![t.clone()];
    let mut cur = t.as_str();
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        out.push(parent.to_string());
        cur = parent;
    }
    out
}

impl AclSet {
    pub fn insert(&mut self, token: &str, acl: Acl) {
        self.acls.insert(canon(token), acl);
    }

    /// One identity's result on `token` for `bit` (module docs).
    pub fn eval_identity(&self, token: &str, descriptor: &str, bit: i64) -> Tri {
        let d = canon(descriptor);
        for t in chain(token) {
            if let Some(acl) = self.acls.get(&t) {
                if let Some(ace) = acl.aces.get(&d) {
                    if ace.deny & bit != 0 {
                        return Tri::Deny;
                    }
                    if ace.allow & bit != 0 {
                        return Tri::Allow;
                    }
                }
                if !acl.inherit {
                    return Tri::NotSet;
                }
            }
        }
        Tri::NotSet
    }

    /// Every descriptor with an ACE on `token`'s effective chain (the walk
    /// stops above an ACL that does not inherit).
    pub fn chain_descriptors(&self, token: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for t in chain(token) {
            if let Some(acl) = self.acls.get(&t) {
                out.extend(acl.aces.keys().cloned());
                if !acl.inherit {
                    break;
                }
            }
        }
        out
    }

    /// Tokens strictly under `prefix/` (canonical).
    pub fn tokens_under(&self, prefix: &str) -> Vec<String> {
        let p = format!("{}/", canon(prefix));
        self.acls
            .range(p.clone()..)
            .take_while(|(k, _)| k.starts_with(&p))
            .map(|(k, _)| k.clone())
            .collect()
    }
}

/// What the evaluator knows about memberships.
#[derive(Debug, Clone, Default)]
pub struct Members {
    /// Canonical group descriptor → canonical member descriptors (all
    /// levels the expansion reached).
    pub groups: BTreeMap<String, BTreeSet<String>>,
    /// Canonical descriptors whose membership is not complete (incomplete
    /// groups and unresolvable descriptors).
    pub incomplete: BTreeSet<String>,
}

impl Members {
    /// The account's identities: itself and every known group containing it.
    pub fn identities_of(&self, account: &str) -> BTreeSet<String> {
        let a = canon(account);
        let mut out: BTreeSet<String> = self
            .groups
            .iter()
            .filter(|(_, m)| m.contains(&a))
            .map(|(g, _)| g.clone())
            .collect();
        out.insert(a);
        out
    }
}

/// An account's decision on `token` for `bit` (module docs).
pub fn decide(acls: &AclSet, members: &Members, account: &str, token: &str, bit: i64) -> Decision {
    let ids = members.identities_of(account);
    let mut allow = false;
    for id in &ids {
        match acls.eval_identity(token, id, bit) {
            Tri::Deny => return Decision::Deny,
            Tri::Allow => allow = true,
            Tri::NotSet => {}
        }
    }
    // A group of unknown membership denied here may hold this account.
    if members
        .incomplete
        .iter()
        .any(|g| !ids.contains(g) && acls.eval_identity(token, g, bit) == Tri::Deny)
    {
        return Decision::Unknown;
    }
    if allow {
        Decision::Allow
    } else {
        Decision::Deny
    }
}

/// Whether any group of unknown membership is denied on `token`.
pub fn unknown_deny(acls: &AclSet, members: &Members, token: &str, bit: i64) -> bool {
    members
        .incomplete
        .iter()
        .any(|g| acls.eval_identity(token, g, bit) == Tri::Deny)
}

/// Whether any group of unknown membership is allowed on `token` (an
/// under-grant to disclose).
pub fn unknown_allow(acls: &AclSet, members: &Members, token: &str, bit: i64) -> bool {
    members
        .incomplete
        .iter()
        .any(|g| acls.eval_identity(token, g, bit) == Tri::Allow)
}

/// The Git Repositories namespace (`2e9eb7ed-…`) [AD6].
pub const GIT_NAMESPACE: &str = "2e9eb7ed-3c0a-47d4-87c1-0ffdd275fd87";
/// The Project namespace (`52d39943-…`) [AD6].
pub const PROJECT_NAMESPACE: &str = "52d39943-cb85-4d7f-8fa8-c6baac873819";
/// The Git read action, by name [AD13].
pub const GIT_READ: &str = "GenericRead";
/// The project read action, by name [AD13].
pub const PROJECT_READ: &str = "GENERIC_READ";

/// The Git token of a project: `repoV2/{p}`.
pub fn project_token(p: &str) -> String {
    format!("repoV2/{}", canon(p))
}
/// The Git token of a repo: `repoV2/{p}/{r}`.
pub fn repo_token(p: &str, r: &str) -> String {
    format!("repoV2/{}/{}", canon(p), canon(r))
}
/// The Project-namespace token of a project.
pub fn project_ns_token(p: &str) -> String {
    format!("$PROJECT:vstfs:///Classification/TeamProject/{}", canon(p))
}

/// Resolve a bit by action name: exactly one action with that name and a
/// single-bit value, else `None` (registration fails, §20.4).
pub fn resolve_bit(actions: &[(String, i64)], name: &str) -> Option<i64> {
    let mut found = actions.iter().filter(|(n, _)| n == name);
    let (_, bit) = found.next()?;
    if found.next().is_some() || *bit <= 0 || bit.count_ones() != 1 {
        return None;
    }
    Some(*bit)
}

/// The ref tokens of a repo that trigger the conservative branch rule
/// (§20.4): any ACL on `repoV2/{p}/{r}/refs` itself (every branch and tag
/// token inherits from it) or under it, with a `bit` Deny for any
/// descriptor, or that does not inherit.
pub fn triggered_refs(acls: &AclSet, repo_token: &str, bit: i64) -> Vec<String> {
    let refs = canon(&format!("{repo_token}/refs"));
    let own = acls.acls.contains_key(&refs).then(|| refs.clone());
    own.into_iter()
        .chain(acls.tokens_under(&refs))
        .filter(|t| {
            let acl = &acls.acls[t];
            !acl.inherit || acl.aces.values().any(|a| a.deny & bit != 0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    const R: i64 = 2;

    fn acl(inherit: bool, aces: &[(&str, i64, i64)]) -> Acl {
        Acl {
            inherit,
            aces: aces
                .iter()
                .map(|(d, a, n)| {
                    (
                        canon(d),
                        Ace {
                            allow: *a,
                            deny: *n,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn chain_is_nearest_first() {
        assert_eq!(
            chain("repoV2/P/R/refs/heads/6d00"),
            vec![
                "repov2/p/r/refs/heads/6d00",
                "repov2/p/r/refs/heads",
                "repov2/p/r/refs",
                "repov2/p/r",
                "repov2/p",
                "repov2"
            ]
        );
    }

    #[test]
    fn nearest_wins_and_inherit_stop_keeps_own_aces() {
        let mut s = AclSet::default();
        s.insert("repoV2", acl(true, &[("g", R, 0)]));
        s.insert("repoV2/p", acl(true, &[("g", 0, R)]));
        s.insert("repoV2/p/r", acl(true, &[("g", R, 0)]));
        assert_eq!(s.eval_identity("repoV2/p/r", "G", R), Tri::Allow);
        assert_eq!(s.eval_identity("repoV2/p/other", "g", R), Tri::Deny);
        // Broken inheritance with no ACE for g: not set, the root Allow
        // above is not reached.
        s.insert("repoV2/p/x", acl(false, &[("h", R, 0)]));
        assert_eq!(s.eval_identity("repoV2/p/x", "g", R), Tri::NotSet);
        assert_eq!(s.eval_identity("repoV2/p/x", "h", R), Tri::Allow);
        // Allow and Deny of the same bit in one ACE: Deny.
        s.insert("repoV2/q", acl(true, &[("g", R, R)]));
        assert_eq!(s.eval_identity("repoV2/q/r", "g", R), Tri::Deny);
    }

    #[test]
    fn deny_from_any_group_wins_and_unknown_deny_blocks() {
        let mut s = AclSet::default();
        s.insert(
            "repoV2/p",
            acl(true, &[("readers", R, 0), ("blocked", 0, R)]),
        );
        let mut m = Members::default();
        m.groups
            .insert("readers".into(), ["u1", "u2"].map(String::from).into());
        m.groups
            .insert("blocked".into(), ["u2"].map(String::from).into());
        assert_eq!(decide(&s, &m, "u1", "repoV2/p/r", R), Decision::Allow);
        assert_eq!(decide(&s, &m, "u2", "repoV2/p/r", R), Decision::Deny);
        assert_eq!(decide(&s, &m, "u3", "repoV2/p/r", R), Decision::Deny);
        m.incomplete.insert("blocked".into());
        assert_eq!(decide(&s, &m, "u1", "repoV2/p/r", R), Decision::Unknown);
        // An incomplete group on the Allow side only under-grants.
        m.incomplete.clear();
        m.incomplete.insert("readers".into());
        assert_eq!(decide(&s, &m, "u1", "repoV2/p/r", R), Decision::Allow);
        assert!(unknown_allow(&s, &m, "repoV2/p/r", R));
    }

    #[test]
    fn bits_resolve_by_name_only() {
        let a = vec![
            ("Administer".to_string(), 1),
            ("GenericRead".to_string(), 2),
        ];
        assert_eq!(resolve_bit(&a, "GenericRead"), Some(2));
        assert_eq!(resolve_bit(&a, "Nope"), None);
        let dup = vec![
            ("GenericRead".to_string(), 2),
            ("GenericRead".to_string(), 4),
        ];
        assert_eq!(resolve_bit(&dup, "GenericRead"), None);
        let multi = vec![("GenericRead".to_string(), 6)];
        assert_eq!(resolve_bit(&multi, "GenericRead"), None);
    }

    #[test]
    fn ref_trigger() {
        let mut s = AclSet::default();
        s.insert("repoV2/p/r", acl(true, &[("g", R, 0)]));
        s.insert("repoV2/p/r/refs/heads/aa", acl(true, &[("g", 4, 0)]));
        assert!(triggered_refs(&s, "repoV2/p/r", R).is_empty());
        s.insert("repoV2/p/r/refs/heads/bb", acl(true, &[("g", 0, R)]));
        s.insert("repoV2/p/r/refs/tags/cc", acl(false, &[]));
        s.insert("repoV2/p/rr/refs/heads/dd", acl(false, &[]));
        assert_eq!(
            triggered_refs(&s, "repoV2/p/r", R),
            vec!["repov2/p/r/refs/heads/bb", "repov2/p/r/refs/tags/cc"]
        );
        // An ACL on `…/refs` itself: every branch inherits it.
        let mut s = AclSet::default();
        s.insert("repoV2/p/r", acl(true, &[("g", R, 0)]));
        s.insert("repoV2/p/r/refs", acl(true, &[("c", 0, R)]));
        s.insert("repoV2/p/r/refsx", acl(true, &[("c", 0, R)]));
        assert_eq!(triggered_refs(&s, "repoV2/p/r", R), vec!["repov2/p/r/refs"]);
        let mut s = AclSet::default();
        s.insert("repoV2/p/r/refs", acl(false, &[]));
        assert_eq!(triggered_refs(&s, "repoV2/p/r", R), vec!["repov2/p/r/refs"]);
        // `refs` with only an Allow and inheriting: no trigger.
        let mut s = AclSet::default();
        s.insert("repoV2/p/r/refs", acl(true, &[("c", R, 0)]));
        assert!(triggered_refs(&s, "repoV2/p/r", R).is_empty());
    }

    // ---- property suite against a brute-force reference -----------------

    /// Reference evaluator written straight from §20.4, independent of
    /// `AclSet`: explicit parent pointers, explicit transitive closure.
    fn reference(
        tokens: &[(usize, Option<usize>, bool)],
        aces: &BTreeMap<(usize, usize), (bool, bool)>,
        direct: &BTreeMap<usize, BTreeSet<usize>>,
        incomplete: &BTreeSet<usize>,
        account: usize,
        token: usize,
    ) -> Decision {
        // Closure: groups containing the account at any depth.
        let mut ids: BTreeSet<usize> = [account].into();
        loop {
            let before = ids.len();
            for (g, ms) in direct {
                if ms.iter().any(|m| ids.contains(m)) {
                    ids.insert(*g);
                }
            }
            if ids.len() == before {
                break;
            }
        }
        let one = |id: usize| -> Tri {
            let mut t = Some(token);
            while let Some(cur) = t {
                if let Some((a, d)) = aces.get(&(cur, id)) {
                    if *d {
                        return Tri::Deny;
                    }
                    if *a {
                        return Tri::Allow;
                    }
                }
                let (_, parent, inherit) = tokens[cur];
                if !inherit {
                    return Tri::NotSet;
                }
                t = parent;
            }
            Tri::NotSet
        };
        let r: Vec<Tri> = ids.iter().map(|i| one(*i)).collect();
        if r.contains(&Tri::Deny) {
            return Decision::Deny;
        }
        if incomplete
            .iter()
            .any(|g| !ids.contains(g) && one(*g) == Tri::Deny)
        {
            return Decision::Unknown;
        }
        if r.contains(&Tri::Allow) {
            Decision::Allow
        } else {
            Decision::Deny
        }
    }

    /// Random hierarchies, inherit flags, ACEs and nested groups: the
    /// evaluator must equal the reference, and the safety invariants hold.
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn property_matches_reference_and_invariants() {
        let mut rng = ChaCha8Rng::seed_from_u64(0xad0);
        for _case in 0..400 {
            // Tokens: 0 = repoV2, 1 = project, 2..4 = repos, 5..8 = refs.
            let mut tokens: Vec<(usize, Option<usize>, bool)> = vec![(0, None, true)];
            let mut names = vec!["repoV2".to_string()];
            tokens.push((1, Some(0), rng.random_bool(0.8)));
            names.push("repoV2/p".into());
            for r in 0..3 {
                tokens.push((tokens.len(), Some(1), rng.random_bool(0.8)));
                names.push(format!("repoV2/p/r{r}"));
            }
            for k in 0..4 {
                let parent = 2 + rng.random_range(0..3);
                tokens.push((tokens.len(), Some(parent), rng.random_bool(0.8)));
                names.push(format!("{}/refs/heads/{k:02x}", names[parent]));
            }
            // Identities: 0..4 accounts, 4..8 groups.
            let mut direct: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
            for g in 4..8 {
                let mut ms = BTreeSet::new();
                for m in 0..8 {
                    if m != g && rng.random_bool(0.3) {
                        ms.insert(m);
                    }
                }
                direct.insert(g, ms);
            }
            let mut aces = BTreeMap::new();
            for t in 0..tokens.len() {
                for id in 0..8 {
                    if rng.random_bool(0.2) {
                        aces.insert((t, id), (rng.random_bool(0.6), rng.random_bool(0.3)));
                    }
                }
            }
            let incomplete: BTreeSet<usize> = (4..8).filter(|_| rng.random_bool(0.2)).collect();
            let build = |aces: &BTreeMap<(usize, usize), (bool, bool)>| {
                let mut s = AclSet::default();
                for (t, _, inherit) in &tokens {
                    let mut a = Acl {
                        inherit: *inherit,
                        aces: BTreeMap::new(),
                    };
                    for ((tt, id), (al, de)) in aces {
                        if tt == t {
                            a.aces.insert(
                                format!("d{id}"),
                                Ace {
                                    allow: if *al { R } else { 0 },
                                    deny: if *de { R } else { 0 },
                                },
                            );
                        }
                    }
                    s.insert(&names[*t], a);
                }
                s
            };
            // Members: the full transitive closure of each group.
            let mut m = Members::default();
            for g in 4..8 {
                let mut seen: BTreeSet<usize> = BTreeSet::new();
                let mut todo = vec![g];
                while let Some(x) = todo.pop() {
                    for y in direct.get(&x).into_iter().flatten() {
                        if seen.insert(*y) {
                            todo.push(*y);
                        }
                    }
                }
                m.groups.insert(
                    format!("d{g}"),
                    seen.into_iter().map(|i| format!("d{i}")).collect(),
                );
            }
            m.incomplete = incomplete.iter().map(|g| format!("d{g}")).collect();
            let s = build(&aces);
            for acct in 0..4 {
                for t in 0..tokens.len() {
                    let want = reference(&tokens, &aces, &direct, &incomplete, acct, t);
                    let got = decide(&s, &m, &format!("d{acct}"), &names[t], R);
                    assert_eq!(got, want, "acct {acct} token {}", names[t]);
                }
            }
            // Invariant: flipping any ACE toward Deny never adds an Allow.
            let keys: Vec<_> = aces.keys().copied().collect();
            if let Some(k) = keys.get(rng.random_range(0..keys.len().max(1))) {
                let mut worse = aces.clone();
                worse.insert(*k, (false, true));
                let s2 = build(&worse);
                for acct in 0..4 {
                    for t in 0..tokens.len() {
                        let before = decide(&s, &m, &format!("d{acct}"), &names[t], R);
                        let after = decide(&s2, &m, &format!("d{acct}"), &names[t], R);
                        assert!(
                            !(after == Decision::Allow && before != Decision::Allow),
                            "a Deny flip added a grant"
                        );
                    }
                }
            }
            // Invariant: an incomplete group denied on a token yields no
            // Allow there for anyone outside its known members.
            for g in &incomplete {
                for t in 0..tokens.len() {
                    if s.eval_identity(&names[t], &format!("d{g}"), R) == Tri::Deny {
                        for acct in 0..4 {
                            assert_ne!(
                                decide(&s, &m, &format!("d{acct}"), &names[t], R),
                                Decision::Allow
                            );
                        }
                    }
                }
            }
        }
    }
}
