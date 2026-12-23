//! Principals and authentication (design §3.1, §3.2).
//!
//! The principal comes **only** from the bearer token. No tool argument,
//! other header, MCP session id or snapshot token can name or change it.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Opaque, stable principal id. Never derived from a request parameter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrincipalId(String);

impl PrincipalId {
    /// A principal id.
    pub fn new(id: impl Into<String>) -> Self {
        PrincipalId(id.into())
    }

    /// The id string (for logs and lease keys).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PrincipalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What kind of caller a principal is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrincipalKind {
    /// A person.
    #[default]
    User,
    /// A service account (harness, CI, an agent runner).
    Service,
}

/// Reserved for P7 scoped agent tokens `{scope, ttl, tools}`. There are no
/// restrictions yet; the type exists so adding them is not a breaking change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Restriction {}

/// An authenticated caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Principal {
    /// Stable id. Lease and visibility keys use this.
    pub id: PrincipalId,
    /// For logs only. Synthetic dev identities use `@example.test`.
    #[serde(default)]
    pub display: String,
    /// User or service.
    #[serde(default)]
    pub kind: PrincipalKind,
    /// Always `None` for now (P7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<Restriction>,
    /// When the bearer that authenticated this request stops working (unix
    /// ms), if the credential itself says so: the validated `exp` of an
    /// identity provider's token. Set only by an authenticator after it
    /// verified the token; never read from config or any stored form
    /// (`serde(skip)`), and not part of who the caller is (equality
    /// ignores it). For `GET /v1/whoami`.
    #[serde(skip)]
    pub token_expires_at: Option<i64>,
}

/// Who the caller is: the id, display name, kind and restriction. The
/// token's expiry is per request, not identity.
///
/// The struct is destructured without `..`, so a new field does not
/// compile until it is either compared here or ignored with a reason: a
/// web session (`require_session`) ends when this comparison fails, so an
/// identity or permission field left out would let a session survive a
/// change to it.
impl PartialEq for Principal {
    fn eq(&self, o: &Self) -> bool {
        let Principal {
            id,
            display,
            kind,
            restriction,
            // Ignored: the expiry of the token presented with this request,
            // not who the caller is. The same stored token gives the same
            // `exp`, and a different caller differs in `id`.
            token_expires_at: _,
        } = self;
        *id == o.id && *display == o.display && *kind == o.kind && *restriction == o.restriction
    }
}

impl Eq for Principal {}

impl Principal {
    /// A user principal whose display name is its id.
    pub fn user(id: impl Into<String>) -> Self {
        let id = id.into();
        Principal {
            display: id.clone(),
            id: PrincipalId(id),
            kind: PrincipalKind::User,
            restriction: None,
            token_expires_at: None,
        }
    }
}

/// The one authentication failure. Missing header, malformed header and
/// unknown token are indistinguishable (design §3.2).
///
/// [`AuthError::Unavailable`] is not a refusal: the authenticator could
/// not read what it authenticates against (the enrolled principals' store,
/// R124 `team-eval.md` §1.5). It is mapped at exactly three sites: the
/// bearer middleware answers the not-ready 503, a UI page keeps the
/// session and serves a fixed 503 page, and the sign-in form serves the
/// same page instead of "wrong token". The OIDC authenticator and
/// [`StaticTokens`] never return it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// Not authenticated. No detail, ever.
    #[error("unauthorized")]
    Unauthorized,
    /// The authenticator's state could not be read; nothing was decided.
    #[error("unavailable")]
    Unavailable,
}

/// Turns a bearer token into a principal.
pub trait Authenticator: Send + Sync + std::fmt::Debug {
    /// `bearer` is the raw token after `"Bearer "`. Errors are uniform.
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError>;

    /// Authenticate a whole `Authorization` header value (or its absence).
    /// Every malformed shape gives the same [`AuthError::Unauthorized`].
    fn authenticate_header(&self, header: Option<&str>) -> Result<Principal, AuthError> {
        let h = header.ok_or(AuthError::Unauthorized)?;
        let (scheme, token) = h.split_once(' ').ok_or(AuthError::Unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() || token.contains(' ') {
            return Err(AuthError::Unauthorized);
        }
        self.authenticate(token)
    }

    /// The key-set fetch counter of an authenticator that verifies tokens
    /// against a fetched key set (OIDC), read before authenticating; see
    /// [`authenticate_header_waiting`]. `None` (the default): nothing to
    /// wait for.
    fn key_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }

    /// After `bearer` was refused: whether waiting for the next key-set
    /// fetch to end (past `epoch`) could change the answer, because the
    /// token names a key the cached set lacks and a fetch is requested or
    /// running, or a fetch has ended since `epoch` and the set now holds
    /// the key. Never blocks, never starts a fetch. Default `false`.
    fn key_refetch_may_help(&self, _bearer: &str, _epoch: u64) -> bool {
        false
    }

    /// The second attempt of [`authenticate_header_waiting`], for a token
    /// already refused once (and counted and logged then): an
    /// implementation may skip counting a second refusal. Default:
    /// [`Authenticator::authenticate`].
    fn authenticate_again(&self, bearer: &str) -> Result<Principal, AuthError> {
        self.authenticate(bearer)
    }

    /// When `p`'s credential expires (unix ms), for `GET /v1/whoami`'s
    /// `expires_at`: the principal's own end of access (an enrolled
    /// token's). `None` (the default): none (config principals, OIDC, whose
    /// access token's own expiry is [`Principal::token_expires_at`]).
    fn principal_expiry(&self, _p: &PrincipalId) -> Option<i64> {
        None
    }
}

/// The longest a request refused for an unknown signing key waits for the
/// key-set fetch that refusal requested (or joined) **[T]**. Waiting holds
/// no thread; past it the refusal stands.
pub const KEY_REFETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// [`Authenticator::authenticate_header`], and once more after the key set
/// has been refetched when the first refusal was for an unknown signing
/// key (a provider that rotated its key: `docs/status/oidc-second-idp.md`
/// L1).
///
/// - The refetch itself is the cache's early refresh: requested by the
///   refusal, at most one per `jwks_min_refresh_interval_s` for the whole
///   process, from the configured key set URL only. Nothing here fetches.
/// - Every concurrent caller waits on the same fetch, at most
///   [`KEY_REFETCH_WAIT`], without holding a thread. When no fetch is
///   requested or running (the interval has not passed), the refusal is
///   returned at once, as before.
/// - A fetch that fails or does not end in time leaves the first refusal.
pub async fn authenticate_header_waiting(
    auth: &dyn Authenticator,
    header: Option<&str>,
) -> Result<Principal, AuthError> {
    let rx = auth.key_epoch();
    let before = rx.as_ref().map(|r| *r.borrow());
    let first = auth.authenticate_header(header);
    // Only a refusal may be retried; `Unavailable` is returned as is.
    let (Err(AuthError::Unauthorized), Some(mut rx), Some(before)) = (&first, rx, before) else {
        return first;
    };
    // The same shape rule as `authenticate_header`: a second attempt never
    // accepts what the first refused for its shape.
    let Some(token) = header
        .and_then(|h| h.split_once(' '))
        .filter(|(scheme, t)| {
            scheme.eq_ignore_ascii_case("bearer") && !t.is_empty() && !t.contains(' ')
        })
        .map(|(_, t)| t)
    else {
        return first;
    };
    if !auth.key_refetch_may_help(token, before) {
        return first;
    }
    match tokio::time::timeout(KEY_REFETCH_WAIT, rx.wait_for(|n| *n != before)).await {
        Ok(Ok(_)) => auth.authenticate_again(token),
        _ => first,
    }
}

/// The BLAKE3 hash of a token, as lowercase hex (what the token file holds;
/// printed by `lanternfish-server token-hash`).
pub fn token_hash_hex(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

/// Constant-time equality of two 32-byte values: no early exit.
pub fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    // Keep the fold from being turned into a short-circuit compare.
    std::hint::black_box(d) == 0
}

/// One line of the dev token file. The file's structs refuse unknown
/// keys (R46): a key that is not part of the format may be a token typed
/// in the wrong place, so it is refused, never ignored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenEntryFile {
    blake3: String,
    principal: PrincipalFile,
}

/// The file's form of a [`Principal`]. A separate type so the file can
/// refuse unknown keys without changing how `Principal` deserializes
/// elsewhere.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrincipalFile {
    id: String,
    #[serde(default)]
    display: String,
    #[serde(default)]
    kind: PrincipalKind,
    /// Reserved (P7): accepted only as `null` or `{}`, as before.
    #[serde(default)]
    restriction: Option<RestrictionFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestrictionFile {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenFile {
    tokens: Vec<TokenEntryFile>,
}

struct TokenEntry {
    hash: [u8; 32],
    principal: Principal,
}

/// Dev-mode static tokens (design §3.2). The file holds BLAKE3 hashes, never
/// raw tokens:
///
/// ```json
/// {"tokens":[{"blake3":"<64 hex>","principal":{"id":"bob","display":"bob@example.test"}}]}
/// ```
pub struct StaticTokens {
    entries: Vec<TokenEntry>,
    /// Bearer tokens that matched no entry (`lf_auth_failures_total`,
    /// `mode="static"`). A count only: nothing of the token is kept.
    refused: Arc<AtomicU64>,
}

impl fmt::Debug for StaticTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print hashes or principals' tokens; a count is enough.
        f.debug_struct("StaticTokens")
            .field("entries", &self.entries.len())
            .finish()
    }
}

/// The largest token file read (the daemon's secret-file cap, too).
pub const MAX_TOKEN_FILE_BYTES: usize = 4 << 20;

/// Why a token file was refused.
///
/// The token file is a secret file and hostile input (R46): no variant
/// carries a byte of its content. A parse error keeps only serde_json's
/// category and the line and column; an entry is named by its index
/// (counted from 0) with a fixed reason, never by its hash or principal.
#[derive(Debug, thiserror::Error)]
pub enum TokenFileError {
    /// Could not read the file.
    #[error("token file {path}: {source}")]
    Io {
        /// The file.
        path: String,
        /// The cause.
        source: std::io::Error,
    },
    /// The file is group- or world-accessible.
    #[error("token file {path} is accessible by group or others (mode {mode:o}); chmod 600 it")]
    Permissions {
        /// The file.
        path: String,
        /// Its mode bits.
        mode: u32,
    },
    /// The file is larger than [`MAX_TOKEN_FILE_BYTES`].
    #[error("token file: larger than {max} bytes")]
    TooLarge {
        /// The cap.
        max: usize,
    },
    /// Not JSON, or JSON not of the token file's shape: wrong types,
    /// unknown, missing or duplicate keys, unknown `kind`, truncated,
    /// empty or not UTF-8.
    #[error("token file: {what} at line {line}, column {column}")]
    Parse {
        /// serde_json's category, as fixed text.
        what: &'static str,
        /// Line (from 1).
        line: usize,
        /// Column (from 1; 0 at the start of a line).
        column: usize,
    },
    /// A parsed entry that is not usable.
    #[error("token file: entry {index}: {reason}")]
    Entry {
        /// The entry's index in `tokens`, counted from 0.
        index: usize,
        /// Fixed text.
        reason: &'static str,
    },
}

impl TokenFileError {
    /// A serde_json error, reduced to its category and position. The
    /// error itself is dropped: its text can quote the file (`invalid
    /// type: string "…"`, `unknown variant `…``, `unknown field `…``).
    fn parse(e: &serde_json::Error) -> Self {
        use serde_json::error::Category;
        TokenFileError::Parse {
            what: match e.classify() {
                Category::Syntax => "invalid syntax",
                Category::Data => "invalid data",
                Category::Eof => "unexpected end of input",
                Category::Io => "read error",
            },
            line: e.line(),
            column: e.column(),
        }
    }

    fn entry(index: usize, reason: &'static str) -> Self {
        TokenFileError::Entry { index, reason }
    }
}

/// Whether `id` may name a principal in the token file: 1 to 256 bytes,
/// no whitespace or control character (the daemon's rule for
/// `[[principal]] id`).
fn valid_principal_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl StaticTokens {
    /// Parse a token file's JSON (no permission check; see [`StaticTokens::load`]).
    pub fn from_json_str(json: &str) -> Result<Self, TokenFileError> {
        Self::from_json_bytes(json.as_bytes())
    }

    /// Parse a token file's bytes (no permission check; see
    /// [`StaticTokens::load`]). The one parser of the token file, used by
    /// `lanternfish-server serve --tokens` and by the daemon's `run` and
    /// `check-config` alike. Bytes that are not UTF-8 are a syntax error.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, TokenFileError> {
        if bytes.len() > MAX_TOKEN_FILE_BYTES {
            return Err(TokenFileError::TooLarge {
                max: MAX_TOKEN_FILE_BYTES,
            });
        }
        let f: TokenFile = serde_json::from_slice(bytes).map_err(|e| TokenFileError::parse(&e))?;
        let mut entries = Vec::with_capacity(f.tokens.len());
        let mut seen = std::collections::HashSet::new();
        for (i, t) in f.tokens.into_iter().enumerate() {
            let hash = parse_hash(&t.blake3).ok_or_else(|| {
                TokenFileError::entry(i, "blake3 must be 64 lowercase hex characters")
            })?;
            if !valid_principal_id(&t.principal.id) {
                return Err(TokenFileError::entry(
                    i,
                    "principal id must be 1 to 256 bytes with no whitespace or control character",
                ));
            }
            if !seen.insert(hash) {
                return Err(TokenFileError::entry(i, "duplicate token hash"));
            }
            let p = t.principal;
            entries.push(TokenEntry {
                hash,
                principal: Principal {
                    id: PrincipalId(p.id),
                    display: p.display,
                    kind: p.kind,
                    restriction: p.restriction.map(|_| Restriction::default()),
                    token_expires_at: None,
                },
            });
        }
        Ok(StaticTokens {
            entries,
            refused: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Count refused tokens into `counter` (shared with the operator
    /// listener, which renders it) instead of a private one.
    #[must_use]
    pub fn with_refusal_counter(mut self, counter: Arc<AtomicU64>) -> Self {
        self.refused = counter;
        self
    }

    /// Bearer tokens refused so far. Only a token that was presented and
    /// matched no entry counts; a missing or malformed `Authorization`
    /// header is refused before this layer (as in OIDC mode).
    pub fn refused_total(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Load a token file, refusing one that is group- or world-accessible.
    pub fn load(path: &Path) -> Result<Self, TokenFileError> {
        let shown = path.display().to_string();
        let io = |source| TokenFileError::Io {
            path: shown.clone(),
            source,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).map_err(io)?.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(TokenFileError::Permissions {
                    path: shown.clone(),
                    mode: mode & 0o777,
                });
            }
        }
        // Read at most one byte past the cap, so a huge file is refused
        // without reading it whole.
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| {
                use std::io::Read;
                f.take(MAX_TOKEN_FILE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(io)?;
        Self::from_json_bytes(&bytes)
    }

    /// Compare `hash` (the BLAKE3 hash of a bearer) against **every**
    /// entry, with no early exit and nothing counted: how many entries
    /// matched, and the last matching principal. For an authenticator that
    /// adds other credentials beside the file (R124's enrolled principals),
    /// which decides and counts itself.
    pub fn scan(&self, hash: &[u8; 32]) -> (usize, Option<&Principal>) {
        let mut n = 0usize;
        let mut found: Option<usize> = None;
        for (i, e) in self.entries.iter().enumerate() {
            let m = ct_eq(&e.hash, hash);
            n += usize::from(m);
            if m {
                found = Some(i);
            }
        }
        (n, found.map(|i| &self.entries[i].principal))
    }

    /// Count one refused bearer (`unknown_token`), for an authenticator
    /// built over this one.
    pub fn count_refused(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    /// Every principal id in the file (for the daemon's reserved-prefix
    /// check).
    pub fn principal_ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.principal.id.as_str())
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn parse_hash(hex: &str) -> Option<[u8; 32]> {
    let b = hex.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = (nib(b[2 * i])? << 4) | nib(b[2 * i + 1])?;
    }
    Some(out)
}

impl Authenticator for StaticTokens {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        let h: [u8; 32] = *blake3::hash(bearer.as_bytes()).as_bytes();
        // Compare against every entry; no early exit on a match.
        let mut found: Option<usize> = None;
        for (i, e) in self.entries.iter().enumerate() {
            if ct_eq(&e.hash, &h) {
                found = Some(i);
            }
        }
        match found {
            Some(i) => Ok(self.entries[i].principal.clone()),
            None => {
                self.refused.fetch_add(1, Ordering::Relaxed);
                Err(AuthError::Unauthorized)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::oplog::ticks::Ticks;

    #[test]
    fn refused_tokens_are_counted_without_keeping_them() {
        let t = tokens();
        assert_eq!(t.refused_total(), 0);
        t.authenticate("alice-secret").unwrap();
        // Shape refusals never reach the token check.
        for h in [None, Some("Basic abc"), Some("Bearer"), Some("Bearer a b")] {
            assert!(t.authenticate_header(h).is_err());
        }
        assert_eq!(t.refused_total(), 0);
        for bad in ["nope", "alice-secre", "ALICE-SECRET", "x"] {
            assert!(t.authenticate(bad).is_err());
        }
        assert!(t.authenticate_header(Some("Bearer nope")).is_err());
        assert_eq!(t.refused_total(), 5);
        // A shared counter sees the same count.
        let c = Arc::new(AtomicU64::new(0));
        let t = tokens().with_refusal_counter(c.clone());
        assert!(t.authenticate("nope").is_err());
        assert_eq!(c.load(Ordering::Relaxed), 1);
    }

    fn tokens() -> StaticTokens {
        let json = serde_json::json!({"tokens": [
            {"blake3": token_hash_hex("alice-secret"), "principal": {"id": "alice", "display": "alice@example.test"}},
            {"blake3": token_hash_hex("bot-secret"), "principal": {"id": "ci", "display": "ci@example.test", "kind": "service"}},
        ]});
        StaticTokens::from_json_str(&json.to_string()).unwrap()
    }

    #[test]
    fn accepts_known_tokens() {
        let t = tokens();
        let p = t.authenticate("alice-secret").unwrap();
        assert_eq!(p.id.as_str(), "alice");
        assert_eq!(p.kind, PrincipalKind::User);
        let p = t.authenticate("bot-secret").unwrap();
        assert_eq!(p.kind, PrincipalKind::Service);
    }

    #[test]
    fn rejections_are_uniform() {
        let t = tokens();
        let cases: &[Option<&str>] = &[
            None,
            Some(""),
            Some("Bearer"),
            Some("Bearer "),
            Some("Basic alice-secret"),
            Some("Bearer alice-secret extra"),
            Some("Bearer alice-secreT"),
            Some("Bearer alice-secret\n"),
            Some("Bearer bob"),
            Some("Bearer "),
        ];
        for c in cases {
            assert_eq!(
                t.authenticate_header(*c),
                Err(AuthError::Unauthorized),
                "{c:?}"
            );
        }
        // The token's hash is never itself a token.
        assert_eq!(
            t.authenticate(&token_hash_hex("alice-secret")),
            Err(AuthError::Unauthorized)
        );
        assert_eq!(AuthError::Unauthorized.to_string(), "unauthorized");
        assert_eq!(
            t.authenticate_header(Some("bearer alice-secret"))
                .unwrap()
                .id
                .as_str(),
            "alice"
        );
    }

    #[test]
    fn debug_shows_no_hashes() {
        let t = tokens();
        let d = format!("{t:?}");
        assert_eq!(d, "StaticTokens { entries: 2 }");
        assert!(!d.contains(&token_hash_hex("alice-secret")));
    }

    #[test]
    fn bad_files_are_refused() {
        for bad in [
            r#"{"tokens":[{"blake3":"xyz","principal":{"id":"a"}}]}"#.to_string(),
            format!(
                r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"a"}}}}]}}"#,
                token_hash_hex("t").to_uppercase()
            ),
            format!(
                r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a"}}}},{{"blake3":"{h}","principal":{{"id":"b"}}}}]}}"#,
                h = token_hash_hex("t")
            ),
            format!(
                r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":""}}}}]}}"#,
                token_hash_hex("t")
            ),
            "not json".to_string(),
        ] {
            assert!(StaticTokens::from_json_str(&bad).is_err(), "{bad}");
        }
    }

    /// R46: the token file is a secret file. Every refusal names a
    /// category with a line and column, or an entry by index, and never
    /// quotes a byte of the file (`Display` and `Debug` alike).
    #[test]
    fn hostile_files_are_refused_without_quoting_them() {
        const M: &str = "FAKESECRET_r46";
        let h = token_hash_hex("t");
        let refused = |bytes: &[u8]| -> String {
            let e = match StaticTokens::from_json_bytes(bytes) {
                Ok(_) => panic!("accepted: {}", String::from_utf8_lossy(bytes)),
                Err(e) => e,
            };
            let (shown, debug) = (e.to_string(), format!("{e:?}"));
            assert!(
                !shown.contains(M) && !debug.contains(M),
                "{shown} / {debug}"
            );
            assert!(!shown.contains("FAKESECRET"), "{shown}");
            shown
        };
        let entry = |id: &str| format!(r#"{{"blake3":"{h}","principal":{{"id":"{id}"}}}}"#);
        let prefixed: Vec<(&str, Vec<u8>, &str)> = vec![
            ("syntax", format!(r#"{{"tokens": {M}}}"#).into_bytes(), "token file: invalid syntax at line 1, column "),
            ("wrong type: principal", format!(r#"{{"tokens":[{{"blake3":"aa","principal":"{M}_tokenfile"}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("wrong type: tokens", format!(r#"{{"tokens":"{M}"}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("wrong type: blake3", format!(r#"{{"tokens":[{{"blake3":["{M}"],"principal":{{"id":"a"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("wrong type: id", format!(r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":{{"{M}":1}}}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("unknown key: top", format!(r#"{{"{M}":1,"tokens":[]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("unknown key: entry", format!(r#"{{"tokens":[{{"blake3":"{h}","{M}":"x","principal":{{"id":"a"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("unknown key: principal", format!(r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a","{M}":"x"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("unknown key's value", format!(r#"{{"tokens":[{{"blake3":"{h}","token":"{M}","principal":{{"id":"a"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("unknown key: restriction", format!(r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a","restriction":{{"{M}":1}}}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("missing blake3", format!(r#"{{"tokens":[{{"principal":{{"id":"{M}"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("missing id", format!(r#"{{"tokens":[{{"blake3":"{h}","principal":{{"display":"{M}"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("missing tokens", b"{}".to_vec(), "token file: invalid data at line 1, column "),
            ("unknown kind", format!(r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a","kind":"{M}"}}}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("duplicate key", format!(r#"{{"tokens":[],"tokens":[{{"blake3":"{M}"}}]}}"#).into_bytes(), "token file: invalid data at line 1, column "),
            ("line counting", format!("{{\n\"tokens\": [\n{{\"blake3\": \"{h}\", \"principal\": {{\"id\": \"a\", \"kind\": \"{M}\"}}}}]}}").into_bytes(), "token file: invalid data at line 3, column "),
            ("truncated", format!(r#"{{"tokens":[{{"blake3":"{M}"#).into_bytes(), "token file: unexpected end of input at line 1, column "),
            ("empty", Vec::new(), "token file: unexpected end of input at line 1, column "),
            ("blank", b"\n\n".to_vec(), "token file: unexpected end of input at line 3, column "),
            ("not UTF-8 in a string", [format!(r#"{{"tokens":[{{"blake3":"{M}"#).as_bytes(), b"\xff\xfe\"}]}".as_slice()].concat(), "token file: invalid syntax at line 1, column "),
            ("not UTF-8", [b"\xff\xfe".as_slice(), M.as_bytes()].concat(), "token file: invalid syntax at line 1, column "),
            ("trailing", format!(r#"{{"tokens":[]}} {M}"#).into_bytes(), "token file: invalid syntax at line 1, column "),
            ("deep", format!("{}{M}", "[".repeat(300)).into_bytes(), "token file: invalid "),
        ];
        for (what, bytes, want) in prefixed {
            let got = refused(&bytes);
            assert!(got.starts_with(want), "{what}: {got}");
        }
        // The reported form of the reproduced defect, on the reproduced
        // file (its marker is `FAKESECRET_tokenfile`).
        assert_eq!(
            refused(br#"{"tokens":[{"blake3":"aa","principal":"FAKESECRET_tokenfile"}]}"#),
            "token file: invalid data at line 1, column 60"
        );
        let huge = [vec![b' '; MAX_TOKEN_FILE_BYTES], M.as_bytes().to_vec()].concat();
        assert_eq!(refused(&huge), "token file: larger than 4194304 bytes");

        // Post-parse validation names the entry by index only.
        let hash = "token file: entry 0: blake3 must be 64 lowercase hex characters";
        let id = "token file: entry 0: principal id must be 1 to 256 bytes with no whitespace or control character";
        let long_id = format!("{M}{}", "x".repeat(250));
        let exact: Vec<(String, String)> = vec![
            (format!(r#"{{"tokens":[{{"blake3":"{M}","principal":{{"id":"a"}}}}]}}"#), hash.into()),
            (format!(r#"{{"tokens":[{{"blake3":"{:a<64}","principal":{{"id":"a"}}}}]}}"#, M), hash.into()),
            (format!(r#"{{"tokens":[{},{{"blake3":"{}","principal":{{"id":"b"}}}}]}}"#, entry("a"), h.to_uppercase()), "token file: entry 1: blake3 must be 64 lowercase hex characters".into()),
            (format!(r#"{{"tokens":[{},{}]}}"#, entry(&format!("{M}_a")), entry(&format!("{M}_b"))), "token file: entry 1: duplicate token hash".into()),
            (format!(r#"{{"tokens":[{}]}}"#, entry(&format!("{M} spaced"))), id.into()),
            (format!(r#"{{"tokens":[{}]}}"#, entry(&format!("{M}\\n"))), id.into()),
            (format!(r#"{{"tokens":[{}]}}"#, entry("")), id.into()),
            (format!(r#"{{"tokens":[{}]}}"#, entry(&long_id)), id.into()),
            (
                format!(
                    r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"a"}}}},{{"blake3":"{}","principal":{{"id":"b"}}}},{}]}}"#,
                    token_hash_hex("t1"),
                    token_hash_hex("t2"),
                    entry(&format!("{M}\\u0007"))
                ),
                "token file: entry 2: principal id must be 1 to 256 bytes with no whitespace or control character".into(),
            ),
        ];
        for (json, want) in exact {
            assert_eq!(refused(json.as_bytes()), want, "{json}");
        }

        // What the format allows is still accepted.
        for ok in [
            format!(
                r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a","display":"a@example.test","kind":"service","restriction":null}}}}]}}"#
            ),
            format!(
                r#"{{"tokens":[{{"blake3":"{h}","principal":{{"id":"a","restriction":{{}}}}}}]}}"#
            ),
            format!(r#"{{"tokens":[{}]}}"#, entry(&"x".repeat(256))),
            r#"{"tokens":[]}"#.to_string(),
        ] {
            let t = StaticTokens::from_json_bytes(ok.as_bytes())
                .unwrap_or_else(|e| panic!("{e}: {ok}"));
            assert!(t.len() <= 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_refuses_readable_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tokens.json");
        let json = format!(
            r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"a"}}}}]}}"#,
            token_hash_hex("t")
        );
        std::fs::write(&p, json).unwrap();
        for mode in [0o644, 0o640, 0o604, 0o660] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(
                    StaticTokens::load(&p),
                    Err(TokenFileError::Permissions { .. })
                ),
                "{mode:o}"
            );
        }
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let t = StaticTokens::load(&p).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t.authenticate("t").unwrap().id.as_str(), "a");
    }

    #[test]
    fn ct_eq_is_equality() {
        let a = [7u8; 32];
        let mut b = a;
        assert!(ct_eq(&a, &b));
        b[31] ^= 1;
        assert!(!ct_eq(&a, &b));
    }

    /// Refuses until `ready`; a fetch "ends" when the test bumps `tx`.
    #[derive(Debug)]
    struct Rotating {
        tx: tokio::sync::watch::Sender<u64>,
        ready: std::sync::atomic::AtomicBool,
        pending: bool,
        tries: std::sync::atomic::AtomicUsize,
    }

    impl Authenticator for Rotating {
        fn authenticate(&self, _bearer: &str) -> Result<Principal, AuthError> {
            self.tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(Principal::user("alice"))
            } else {
                Err(AuthError::Unauthorized)
            }
        }
        fn key_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
            Some(self.tx.subscribe())
        }
        fn key_refetch_may_help(&self, _bearer: &str, _epoch: u64) -> bool {
            self.pending
        }
    }

    fn rotating(pending: bool) -> std::sync::Arc<Rotating> {
        std::sync::Arc::new(Rotating {
            tx: tokio::sync::watch::Sender::new(0),
            ready: false.into(),
            pending,
            tries: 0.into(),
        })
    }

    /// Poll `f` once: `Pending` says it is waiting for something, with no
    /// clock involved.
    fn poll_once<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_authentication_retries_once_after_the_refetch() {
        use std::sync::atomic::Ordering::SeqCst;
        // A fetch ends meanwhile and brings the key: accepted.
        let a = rotating(true);
        let mut call = pin!(authenticate_header_waiting(a.as_ref(), Some("Bearer t")));
        assert!(poll_once(call.as_mut()).is_pending(), "did not wait");
        assert_eq!(a.tries.load(SeqCst), 1);
        a.ready.store(true, SeqCst);
        a.tx.send_modify(|n| *n += 1);
        // Ready at once: the end of the fetch ends the wait, not its bound.
        let Poll::Ready(p) = poll_once(call) else {
            panic!("still waiting after the fetch ended");
        };
        assert_eq!(p.unwrap().id.as_str(), "alice");
        assert_eq!(a.tries.load(SeqCst), 2);

        // Nothing pending: refused at once, one attempt.
        let a = rotating(false);
        let call = pin!(authenticate_header_waiting(a.as_ref(), Some("Bearer t")));
        let ticks = Ticks::start();
        assert!(
            matches!(poll_once(call), Poll::Ready(Err(_))),
            "waited with nothing pending"
        );
        // One poll shows a wait, but not a thread that is blocked in it.
        let took = ticks.elapsed();
        assert!(took < std::time::Duration::from_millis(200), "{took:?}");
        assert_eq!(a.tries.load(SeqCst), 1);

        // A header of the wrong shape is never retried, whatever is pending.
        let a = rotating(true);
        a.ready.store(true, SeqCst);
        for h in [Some("Basic t"), Some("Bearer  t"), Some("Bearer"), None] {
            assert!(
                authenticate_header_waiting(a.as_ref(), h).await.is_err(),
                "{h:?}"
            );
        }
        assert_eq!(a.tries.load(SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_authentication_is_bounded() {
        // Pending, but the fetch never ends: refused after the bound.
        let a = rotating(true);
        let t = std::time::Instant::now();
        let mut call = pin!(authenticate_header_waiting(a.as_ref(), Some("Bearer t")));
        // The ticks counted inside the polls: a thread blocked before or
        // after the wait shows there, a timer that runs late does not.
        let (ticks, mut blocked) = (Ticks::start(), std::time::Duration::ZERO);
        let mut call = std::future::poll_fn(|cx| {
            let before = ticks.elapsed();
            let p = call.as_mut().poll(cx);
            blocked += ticks.elapsed() - before;
            p
        });
        assert!(poll_once(pin!(&mut call)).is_pending(), "did not wait");
        // A second timer of the same runtime, set after the wait's own and
        // one second longer: however late the machine runs them, the
        // wait's ends first.
        let cap = tokio::time::sleep(KEY_REFETCH_WAIT + std::time::Duration::from_secs(1));
        tokio::select! {
            biased;
            r = &mut call => assert!(r.is_err()),
            () = cap => panic!("still waiting a second past the bound"),
        }
        let took = t.elapsed();
        assert!(took >= KEY_REFETCH_WAIT, "{took:?}");
        assert!(
            blocked < std::time::Duration::from_millis(500),
            "blocked its thread: {blocked:?}"
        );
        // A task that blocks the runtime's workers holds up both timers
        // alike, and the wait's still ends first. The ticks have a thread
        // of their own and go on.
        let counted = ticks.elapsed();
        assert!(
            counted < KEY_REFETCH_WAIT + std::time::Duration::from_secs(1),
            "{counted:?}"
        );
        assert_eq!(a.tries.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
