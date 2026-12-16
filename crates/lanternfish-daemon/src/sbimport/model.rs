//! The importer's result (design `sb-import.md` §2.3, §4): the hosts and
//! branch policies to emit, and one [`Item`] per input item with its class.
//!
//! Every string in this module was either written by the importer (fixed
//! text), or passed a validator for its slot before it got here, or is a
//! sanitised JSON pointer. Nothing in a `Plan` is raw input, so its
//! `Debug` form is safe to print.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lanternfish_scm::policy::PolicyDoc;

use crate::config::HostConfig;

/// The class of one input item (§4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// Same meaning in lanternfish.
    Translated,
    /// Emitted with a stated difference in meaning; never wider.
    Differs,
    /// A setting or feature with no effect on which files are indexed or
    /// searchable (timing, concurrency, access, links); every such item
    /// says so (round 7).
    NotTranslated,
    /// Needs an operator fact; the host is left out until it is answered.
    Held,
    /// Cannot be expressed without widening, or not in this build.
    Refused,
    /// Something the source indexed that the generated config will not.
    FalseNegative,
    /// Something the source indexed that the generated config may not:
    /// an exclusion that may match more than the source's did (exit 2,
    /// no answer needed).
    PossibleFalseNegative,
    /// A credential reference or an inline secret, by location only.
    Secret,
    /// Emitted, with a named difference the importer cannot rule out in
    /// either direction (it depends on refs or dates only the host knows):
    /// the 64-revision cut and ambiguous short ref names (§5.1.4). Exit 2.
    Residual,
    /// lanternfish indexes more than the source did: content the source
    /// skipped (its file-size and trigram caps, §6.1), or refs past its
    /// 64-revision cut where no cap may be written (Gerrit, D78). Distinct from every
    /// narrowing class; listed first. Exit 2, or refused by [`WIDENINGS`].
    Wider,
}

/// A known way the generated config indexes more than the source, or may
/// (round 7, review 6). Each has one entry in [`WIDENINGS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Widening {
    /// Content the source skipped by size: `settings.maxFileSize` of 0
    /// (lanternfish's default is kept), and the `**/` copies of carried
    /// `ALWAYS_INDEX_FILE_PATTERNS` (D42).
    FileSizeCap,
    /// `settings.maxTrigramCount` (default 20,000): lanternfish has no
    /// trigram cap.
    TrigramCap,
    /// Tag patterns and the 64-revision cut (OD8, `CAP_TAGS`).
    TagCut,
    /// Ambiguous short ref names (`AMBIGUOUS_REFS`).
    AmbiguousRefs,
    /// The 64-revision cut not kept, on a host kind where a ref cap is
    /// refused (Gerrit, D78; `CAP_REFUSED`): every matching ref is indexed.
    UncappedRevisions,
}

/// What the importer does with a widening.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Written, and listed under this class (exit 2).
    Listed(Class),
    /// Refused: a connection-scoped widening refuses its connection; a
    /// file-wide one refuses the import (exit 1, nothing written).
    Refused,
}

/// **The switch** (owner decision pending, OD8 and review 6 item 1):
/// changing an entry from `Listed(..)` to `Refused` is the whole change.
pub const WIDENINGS: &[(Widening, Disposition)] = &[
    (Widening::FileSizeCap, Disposition::Listed(Class::Wider)),
    (Widening::TrigramCap, Disposition::Listed(Class::Wider)),
    (Widening::TagCut, Disposition::Listed(Class::Residual)),
    (
        Widening::AmbiguousRefs,
        Disposition::Listed(Class::Residual),
    ),
    (
        Widening::UncappedRevisions,
        Disposition::Listed(Class::Wider),
    ),
];

/// The disposition of `w` in [`WIDENINGS`].
pub fn disposition(w: Widening) -> Disposition {
    WIDENINGS
        .iter()
        .find(|(x, _)| *x == w)
        .map_or(Disposition::Refused, |(_, d)| *d)
}

impl Class {
    /// A class that makes the import incomplete (exit 2, §2.1).
    pub fn is_gap(self) -> bool {
        matches!(
            self,
            Class::Refused
                | Class::Held
                | Class::FalseNegative
                | Class::PossibleFalseNegative
                | Class::Residual
                | Class::Wider
        )
    }
}

/// One line of the import's account of the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The connection's checked name, `<connection #n>`, or `None` for a
    /// file-wide item.
    pub conn: Option<String>,
    /// A sanitised JSON pointer into the input (`""` for the whole file
    /// or a class that has no single location).
    pub pointer: String,
    pub class: Class,
    /// Fixed text, plus values that passed their validators.
    pub text: String,
}

/// What became of one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnStatus {
    Translated,
    Differs,
    Held,
    Refused,
}

/// One connection's outcome, in input (key) order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnOutcome {
    /// The checked name, or `<connection #n>`.
    pub label: String,
    /// The source type when it is one of the known types, else `None`.
    pub source_type: Option<&'static str>,
    pub status: ConnStatus,
    /// Host ids this connection yields (empty when held or refused).
    pub hosts: Vec<String>,
}

/// An answer the operator must supply (§9).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Need {
    /// The connection's checked name.
    pub conn: String,
    /// The source type (the answers table).
    pub source_type: &'static str,
    /// The answers key, e.g. `orgs.acme` or `accept_wider_listing`.
    pub key: String,
    /// Fixed text: where to read it.
    pub why: &'static str,
}

/// One generated host: its config (with `policy_file: None`; the writer
/// of slice 2 points it at `policy/<id>.toml`) and its branch policy.
#[derive(Debug, Clone)]
pub struct HostPlan {
    /// Checked by [`super::out::check_host`] (§10.4).
    pub config: super::out::Checked<HostConfig>,
    /// Checked by [`super::out::check_policy`] (§10.4).
    pub policy: super::out::Checked<PolicyDoc>,
    /// The secret files this host's config names, with the role each one
    /// plays (for the report's credentials section).
    pub secrets: Vec<(PathBuf, &'static str)>,
    /// The connections that produced it (plain git merges several).
    pub conns: Vec<String>,
}

/// The pure result of an import.
#[derive(Debug, Clone)]
pub struct Plan {
    pub hosts: Vec<HostPlan>,
    pub items: Vec<Item>,
    pub conns: Vec<ConnOutcome>,
    pub needs: Vec<Need>,
    /// `perms.public_visible_to_all`: lowered to false when any connection
    /// enforced permissions on public repos (§5.1.6); never raised.
    pub public_visible_to_all: bool,
    /// The `[index]` content rules carried from the source (D42).
    pub content: ContentPlan,
}

/// The source's size limit and `ALWAYS_INDEX_FILE_PATTERNS`, carried onto
/// lanternfish's content rules (D42; `docs/design/content-rules.md` §12).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentPlan {
    /// `[index] max_content_bytes`; `None` keeps lanternfish's default
    /// (2 MiB, which is also the source's default).
    pub max_content_bytes: Option<u64>,
    /// `[index] always_index_content`, each a valid glob.
    pub always: Vec<String>,
}

impl Plan {
    /// The outcome code of §2.1: 0 when nothing was refused or held,
    /// else 2. (1, nothing written, is an `Err` of the import.)
    /// Exit 0 only when nothing the source indexed is missing and nothing
    /// is unverified (§2.1): any refusal, held answer, definite or possible
    /// false negative, or residual is exit 2.
    pub fn exit_code(&self) -> i32 {
        if self.items.iter().any(|i| i.class.is_gap()) {
            2
        } else {
            0
        }
    }

    /// Items of one class.
    pub fn of(&self, class: Class) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(move |i| i.class == class)
    }

    /// Items of one connection.
    pub fn for_conn<'a>(&'a self, label: &'a str) -> impl Iterator<Item = &'a Item> {
        self.items
            .iter()
            .filter(move |i| i.conn.as_deref() == Some(label))
    }

    /// The host with this id.
    pub fn host(&self, id: &str) -> Option<&HostPlan> {
        self.hosts.iter().find(|h| h.config.id == id)
    }

    /// Count per class (for the report header).
    pub fn counts(&self) -> BTreeMap<Class, usize> {
        let mut m = BTreeMap::new();
        for i in &self.items {
            *m.entry(i.class).or_insert(0) += 1;
        }
        m
    }
}
