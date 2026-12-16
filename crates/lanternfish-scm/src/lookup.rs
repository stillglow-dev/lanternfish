//! Account lookups for enrollment (R124 slice 2, `docs/design/team-eval.md`
//! §1.3): what a host says an account id or a login is, through the sync
//! identity and the adapter's own client (no redirects, bare origin,
//! bounded body, credentials redacted: TM H5, H7).
//!
//! Every answer here is **untrusted**. The adapters return it raw, with the
//! wire checks of their own endpoint (one row for a login, the asked id
//! answered); the caller applies §1.3's rules before anything is shown or
//! stored: the id must be canonical for the host kind, a login answer must
//! equal the asked login under the host's case rule
//! ([`same_login`]), and every string is cut to [`TEXT_MAX`] characters and
//! escaped. Nothing a lookup returns is stored except the stable id the
//! operator confirms, and nothing is logged but a call count.

/// The longest login, display name or nickname shown, in characters
/// (**[T]**, §1.3).
pub const TEXT_MAX: usize = 64;

/// The most pages of a Bitbucket Cloud member listing read per `lookup`
/// (**[T]**, §1.2): the perms identity's rate budget is the sweeps'.
pub const MEMBER_PAGES_MAX: u32 = 5;

/// The most member rows shown per `lookup` (**[T]**, §1.2).
pub const MEMBER_ROWS_MAX: usize = 50;

/// What to ask the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountQuery {
    /// The stable account id (GitLab and GitHub user id, Gitea uid,
    /// Bitbucket Cloud uuid).
    Id(String),
    /// A login (username). Not on Bitbucket Cloud.
    Login(String),
}

/// What kind of account the host says an answer is (R124 operator UX,
/// N3). Only a person's account is linked; an organisation, a team or a
/// bot is refused by the caller. `Unknown`: the host's answer did not
/// say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKind {
    User,
    Organization,
    Bot,
    Unknown,
}

impl AccountKind {
    /// As shown in the confirmation line.
    pub fn as_str(self) -> &'static str {
        match self {
            AccountKind::User => "user",
            AccountKind::Organization => "organisation",
            AccountKind::Bot => "bot",
            AccountKind::Unknown => "not given",
        }
    }
}

/// One account as the host describes it. Untrusted text, raw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAnswer {
    /// The stable id, as text (the caller checks it is canonical).
    pub id: String,
    /// The login (GitLab `username`, Gitea and GitHub `login`, Bitbucket
    /// `nickname`), when the host sent one.
    pub login: Option<String>,
    /// The display name, when the host sent one.
    pub display: Option<String>,
    /// The account's kind, as the host's answer states it.
    pub kind: AccountKind,
}

/// A bounded member listing (Bitbucket Cloud, §1.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemberListing {
    /// The rows read, in the host's order (at most
    /// `MEMBER_PAGES_MAX` pages of them).
    pub rows: Vec<AccountAnswer>,
    /// The host had more pages than were read: the listing is partial.
    pub more: bool,
    /// The listing's `size`, when the host sent one.
    pub size: Option<u64>,
    /// Requests sent (the only thing logged).
    pub calls: u64,
}

/// Whether `s` is a login this build will put in a request path or query:
/// 1 to 255 of `[A-Za-z0-9._-]`, not starting with `.` or `-`. GitLab,
/// Gitea, Forgejo and GitHub logins all fit; anything else is refused
/// before a request is built (no path injection).
pub fn valid_login(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether the login a host answered is the login that was asked, under
/// that host's case rule: GitLab, Gitea, Forgejo and GitHub match logins
/// ASCII case-insensitively, so the comparison does too. A login answer
/// that fails this is refused, never shown as a match (§1.3).
pub fn same_login(asked: &str, answered: &str) -> bool {
    asked.eq_ignore_ascii_case(answered)
}

/// `s` cut to [`TEXT_MAX`] characters (an ellipsis marks the cut). The
/// caller escapes the result before printing it.
pub fn cut(s: &str) -> String {
    let mut out: String = s.chars().take(TEXT_MAX).collect();
    if s.chars().nth(TEXT_MAX).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_outside_the_charset_never_reach_a_request() {
        for ok in ["jdoe", "J.Doe_2", "a", "x-y"] {
            assert!(valid_login(ok), "{ok}");
        }
        for bad in [
            "", "../admin", "a/b", "a?b", "a%2f", "a b", "-x", ".x", "a\nb", "é",
        ] {
            assert!(!valid_login(bad), "{bad:?}");
        }
        assert!(!valid_login(&"a".repeat(256)));
    }

    #[test]
    fn case_rule_and_cut() {
        assert!(same_login("JDoe", "jdoe"));
        assert!(!same_login("jdoe", "jdoe2"));
        assert_eq!(cut("abc"), "abc");
        let long = "é".repeat(70);
        let c = cut(&long);
        assert_eq!(c.chars().count(), TEXT_MAX + 1);
        assert!(c.ends_with('…'));
    }
}
