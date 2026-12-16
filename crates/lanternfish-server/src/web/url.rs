//! URLs (design `web-ui.md` §4.3, §5.6, §5.8): a strict
//! `application/x-www-form-urlencoded` codec, the parameter sets of each
//! page in one fixed order, [`return_to`] and [`PublicUrl`].
//!
//! - **Strict decoding.** `%` must be followed by two hex digits and the
//!   result must be UTF-8; anything else refuses the whole query. `+` is a
//!   space. Empty `&`-separated pieces are skipped.
//! - **One spelling per view.** Links are built only here, from a constant
//!   route and percent-encoded values, in a fixed parameter order, so the
//!   same view always has the same URL and content never supplies a
//!   scheme, host or path.

use crate::search_code::MAX_K;

/// The query is not strict `x-www-form-urlencoded` UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadQuery;

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Decode one component.
pub fn decode_component(s: &str) -> Result<String, BadQuery> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let (Some(&h), Some(&l)) = (b.get(i + 1), b.get(i + 2)) else {
                    return Err(BadQuery);
                };
                let (Some(h), Some(l)) = (hex(h), hex(l)) else {
                    return Err(BadQuery);
                };
                out.push(h << 4 | l);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| BadQuery)
}

/// Decode a whole query (or form body) into `(name, value)` pairs, in
/// order.
pub fn decode_query(s: &str) -> Result<Vec<(String, String)>, BadQuery> {
    let mut out = Vec::new();
    for piece in s.split('&') {
        if piece.is_empty() {
            continue;
        }
        let (k, v) = piece.split_once('=').unwrap_or((piece, ""));
        out.push((decode_component(k)?, decode_component(v)?));
    }
    Ok(out)
}

/// Percent-encode one component: every byte but the unreserved set
/// (`A-Z a-z 0-9 - . _ ~`) is `%XX`; a space is `+`, as browsers submit
/// forms.
pub fn encode_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            b => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 15) as usize] as char);
            }
        }
    }
    out
}

/// `route?name=value&…`, in the order given; `route` alone without
/// parameters.
pub fn link(route: &'static str, params: &[(&'static str, &str)]) -> String {
    let mut s = String::from(route);
    for (i, (k, v)) in params.iter().enumerate() {
        s.push(if i == 0 { '?' } else { '&' });
        s.push_str(k);
        s.push('=');
        s.push_str(&encode_component(v));
    }
    s
}

/// The search page's parameters (§4.1), as the URL gave them. Empty
/// values are absent: a blank form field is not an argument.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchParams {
    /// `q`.
    pub q: Option<String>,
    /// `k`, verbatim (the tool refuses a bad one).
    pub k: Option<String>,
    /// `refs`, in order.
    pub refs: Vec<String>,
    /// `lpf`, verbatim (`all`, or the tool refuses a bad one).
    pub lpf: Option<String>,
    /// `repo`: search only this repository (design §15.5), verbatim.
    pub repo: Option<String>,
    /// `dir`: and only under this directory (with `repo` only).
    pub dir: Option<String>,
    /// `ctx`: context lines around matches (design §16.2), verbatim (the
    /// tool refuses a bad one).
    pub ctx: Option<String>,
    /// `order`: `canonical` or `rank` (ranking design §8.5), verbatim (the
    /// tool refuses another value); absent is the server's default.
    pub order: Option<String>,
    /// `cursor`: the tool's `cursor` of the previous page, verbatim; the
    /// tool checks it. `/search` only, never `/explain`.
    pub cursor: Option<String>,
}

impl SearchParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated single-valued name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = SearchParams::default();
        for (k, v) in pairs {
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "q" if p.q.is_none() => p.q = Some(v.clone()),
                "k" if p.k.is_none() => p.k = Some(v.clone()),
                "lpf" if p.lpf.is_none() => p.lpf = Some(v.clone()),
                "refs" => p.refs.push(v.clone()),
                "repo" if p.repo.is_none() => p.repo = Some(v.clone()),
                "dir" if p.dir.is_none() => p.dir = Some(v.clone()),
                "ctx" if p.ctx.is_none() => p.ctx = Some(v.clone()),
                "order" if p.order.is_none() => p.order = Some(v.clone()),
                "cursor" if p.cursor.is_none() => p.cursor = Some(v.clone()),
                _ => {}
            }
        }
        // A directory means nothing without its repository.
        if p.repo.is_none() {
            p.dir = None;
        }
        p
    }

    /// The page URL, in the fixed order `q`, `repo`, `dir`, `k`, `refs`…,
    /// `lpf`, `ctx`, `order`, `cursor`.
    pub fn url(&self) -> String {
        self.url_on("/search")
    }

    /// The query help page for the same parameters (design §17.4):
    /// `/explain` with exactly `/search`'s parameters, in the same order,
    /// without `cursor` (a page of the answer is not another query).
    pub fn explain_url(&self) -> String {
        self.first_page().url_on("/explain")
    }

    /// The first page of the same search (no `cursor`).
    pub fn first_page(&self) -> SearchParams {
        SearchParams {
            cursor: None,
            ..self.clone()
        }
    }

    fn url_on(&self, route: &'static str) -> String {
        let mut ps: Vec<(&'static str, &str)> = Vec::new();
        if let Some(q) = &self.q {
            ps.push(("q", q));
        }
        if let Some(r) = &self.repo {
            ps.push(("repo", r));
        }
        if let Some(d) = &self.dir {
            ps.push(("dir", d));
        }
        if let Some(k) = &self.k {
            ps.push(("k", k));
        }
        for r in &self.refs {
            ps.push(("refs", r));
        }
        if let Some(l) = &self.lpf {
            ps.push(("lpf", l));
        }
        if let Some(c) = &self.ctx {
            ps.push(("ctx", c));
        }
        if let Some(o) = &self.order {
            ps.push(("order", o));
        }
        if let Some(c) = &self.cursor {
            ps.push(("cursor", c));
        }
        link(route, &ps)
    }

    /// The same search with `k` doubled (at most [`MAX_K`]), or `None` when
    /// `k` is not a number or already at the maximum.
    pub fn more(&self, k_now: usize) -> Option<SearchParams> {
        if k_now >= MAX_K {
            return None;
        }
        let mut m = self.clone();
        m.k = Some((k_now.saturating_mul(2)).min(MAX_K).to_string());
        Some(m)
    }
}

/// The file view's parameters (§4.2, §4.3), as the URL gave them. Empty
/// values are absent; the first of a repeated name wins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileParams {
    /// `repo`, verbatim.
    pub repo: Option<String>,
    /// `ref`, verbatim (absent: the default branch).
    pub ref_name: Option<String>,
    /// `path`, verbatim.
    pub path: Option<String>,
    /// `at`: the commit a permalink was made at, verbatim (canonicalized by
    /// the page, never here).
    pub at: Option<String>,
    /// `lines`: `n` or `a-b`, verbatim.
    pub lines: Option<String>,
    /// `from`: the first line of the page, verbatim.
    pub from: Option<String>,
}

impl FileParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = FileParams::default();
        for (k, v) in pairs {
            if v.is_empty() {
                continue;
            }
            let slot = match k.as_str() {
                "repo" => &mut p.repo,
                "ref" => &mut p.ref_name,
                "path" => &mut p.path,
                "at" => &mut p.at,
                "lines" => &mut p.lines,
                "from" => &mut p.from,
                _ => continue,
            };
            if slot.is_none() {
                *slot = Some(v.clone());
            }
        }
        p
    }

    /// The page URL, in the fixed order `repo`, `ref`, `path`, `at`,
    /// `lines`, `from`.
    pub fn url(&self) -> String {
        let mut ps: Vec<(&'static str, &str)> = Vec::new();
        for (k, v) in [
            ("repo", &self.repo),
            ("ref", &self.ref_name),
            ("path", &self.path),
            ("at", &self.at),
            ("lines", &self.lines),
            ("from", &self.from),
        ] {
            if let Some(v) = v {
                ps.push((k, v));
            }
        }
        link("/file", &ps)
    }
}

/// Fill `slots` from decoded pairs: unknown names are ignored, empty values
/// are absent, the first of a repeated name wins.
fn fill(pairs: &[(String, String)], slots: &mut [(&'static str, &mut Option<String>)]) {
    for (k, v) in pairs {
        if v.is_empty() {
            continue;
        }
        if let Some((_, slot)) = slots.iter_mut().find(|(n, _)| *n == k.as_str())
            && slot.is_none()
        {
            **slot = Some(v.clone());
        }
    }
}

/// `route?…` from `(name, value)` slots in their order, absent ones left
/// out.
fn link_of(route: &'static str, slots: &[(&'static str, &Option<String>)]) -> String {
    let ps: Vec<(&'static str, &str)> = slots
        .iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (*k, v)))
        .collect();
    link(route, &ps)
}

/// The History tab's parameters (design history §7.4, slice S3):
/// `/history?repo=…[&ref=…]&path=…[&lines=a-b][&cursor=…]`. With
/// `lines` the page lists the commits that changed those lines
/// (`line_history`), else those that changed the path (`file_history`).
/// No snapshot or generation is ever in it; `cursor` is the tool's own
/// lease-bound handle, verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryParams {
    /// `repo`, verbatim.
    pub repo: Option<String>,
    /// `ref`, verbatim (absent: the default branch).
    pub ref_name: Option<String>,
    /// `path`, verbatim.
    pub path: Option<String>,
    /// `at`: the commit a pinned file view showed (S4), verbatim. The
    /// tools read the history from it (a commit id in their `ref`).
    pub at: Option<String>,
    /// `lines`: `n` or `a-b`, verbatim.
    pub lines: Option<String>,
    /// `cursor`: the tool's `results.cursor` of the previous page.
    pub cursor: Option<String>,
}

impl HistoryParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = HistoryParams::default();
        fill(
            pairs,
            &mut [
                ("repo", &mut p.repo),
                ("ref", &mut p.ref_name),
                ("path", &mut p.path),
                ("at", &mut p.at),
                ("lines", &mut p.lines),
                ("cursor", &mut p.cursor),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `repo`, `ref`, `path`, `at`,
    /// `lines`, `cursor`.
    pub fn url(&self) -> String {
        link_of(
            "/history",
            &[
                ("repo", &self.repo),
                ("ref", &self.ref_name),
                ("path", &self.path),
                ("at", &self.at),
                ("lines", &self.lines),
                ("cursor", &self.cursor),
            ],
        )
    }

    /// The first page of the same history (no `cursor`).
    pub fn first_page(&self) -> HistoryParams {
        HistoryParams {
            cursor: None,
            ..self.clone()
        }
    }
}

/// The Blame view's parameters (design history §7.4, slice S3):
/// `/blame?repo=…[&ref=…]&path=…[&from=n]`, `from` the first line of the
/// window (verbatim; the tool refuses a bad one).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlameParams {
    /// `repo`, verbatim.
    pub repo: Option<String>,
    /// `ref`, verbatim (absent: the default branch).
    pub ref_name: Option<String>,
    /// `path`, verbatim.
    pub path: Option<String>,
    /// `at`: the commit a pinned file view showed (S4), verbatim.
    pub at: Option<String>,
    /// `from`: the first line blamed, verbatim.
    pub from: Option<String>,
}

impl BlameParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = BlameParams::default();
        fill(
            pairs,
            &mut [
                ("repo", &mut p.repo),
                ("ref", &mut p.ref_name),
                ("path", &mut p.path),
                ("at", &mut p.at),
                ("from", &mut p.from),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `repo`, `ref`, `path`, `at`,
    /// `from`.
    pub fn url(&self) -> String {
        link_of(
            "/blame",
            &[
                ("repo", &self.repo),
                ("ref", &self.ref_name),
                ("path", &self.path),
                ("at", &self.at),
                ("from", &self.from),
            ],
        )
    }
}

/// Revisions and optional file selected on the compare page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CompareParams {
    pub repo: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub path: Option<String>,
    pub cursor: Option<String>,
}

impl CompareParams {
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = Self::default();
        fill(
            pairs,
            &mut [
                ("repo", &mut p.repo),
                ("base", &mut p.base),
                ("head", &mut p.head),
                ("path", &mut p.path),
                ("cursor", &mut p.cursor),
            ],
        );
        p
    }

    pub fn url(&self) -> String {
        link_of(
            "/compare",
            &[
                ("repo", &self.repo),
                ("base", &self.base),
                ("head", &self.head),
                ("path", &self.path),
                ("cursor", &self.cursor),
            ],
        )
    }
}

/// The repository list's parameters (design §15.2), as the URL gave them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReposParams {
    /// `q`: a literal substring of the repo id (`list_repos`'s `match`).
    pub q: Option<String>,
    /// `host`: the repo id's first `/`-segment, exact.
    pub host: Option<String>,
    /// `after`: list only repo ids after this one in byte order.
    pub after: Option<String>,
}

impl ReposParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = ReposParams::default();
        fill(
            pairs,
            &mut [
                ("q", &mut p.q),
                ("host", &mut p.host),
                ("after", &mut p.after),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `q`, `host`, `after`.
    pub fn url(&self) -> String {
        link_of(
            "/repos",
            &[("q", &self.q), ("host", &self.host), ("after", &self.after)],
        )
    }
}

/// The directory view's parameters (design §15.2), as the URL gave them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeParams {
    /// `repo`, verbatim.
    pub repo: Option<String>,
    /// `ref`, verbatim (absent: the default branch).
    pub ref_name: Option<String>,
    /// `path`, verbatim (absent: the root).
    pub path: Option<String>,
    /// `at`: the commit a pinned file view was showing (design §15.4),
    /// verbatim; only ever compared with the listing's own commit.
    pub at: Option<String>,
}

impl TreeParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = TreeParams::default();
        fill(
            pairs,
            &mut [
                ("repo", &mut p.repo),
                ("ref", &mut p.ref_name),
                ("path", &mut p.path),
                ("at", &mut p.at),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `repo`, `ref`, `path`, `at`.
    pub fn url(&self) -> String {
        link_of(
            "/tree",
            &[
                ("repo", &self.repo),
                ("ref", &self.ref_name),
                ("path", &self.path),
                ("at", &self.at),
            ],
        )
    }

    /// The same view pinned at `at` (`None`: unpinned).
    pub fn pinned(mut self, at: Option<&str>) -> TreeParams {
        self.at = at.map(str::to_string);
        self
    }

    /// The view of `repo` at `rf` (verbatim; `None`: the default branch)
    /// and directory `path` (`""`: the root).
    pub fn of(repo: &str, rf: Option<&str>, path: &str) -> TreeParams {
        TreeParams {
            repo: Some(repo.to_string()),
            ref_name: rf.map(str::to_string),
            path: (!path.is_empty()).then(|| path.to_string()),
            at: None,
        }
    }
}

/// The symbol page's parameters (design §16.3), as the URL gave them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymbolParams {
    /// `sym`, verbatim (the tool checks it).
    pub sym: Option<String>,
    /// `kind`: `definitions` (absent) or `references`.
    pub kind: Option<String>,
    /// `repo`, verbatim.
    pub repo: Option<String>,
    /// `ref`, verbatim (absent: the default branch).
    pub ref_name: Option<String>,
    /// `in`: `repo` (absent, with a `repo`) or `all`.
    pub scope: Option<String>,
    /// `cursor`: the tool's `results.cursor` of the previous page (D47
    /// item 3), verbatim; the tool checks it.
    pub cursor: Option<String>,
}

impl SymbolParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = SymbolParams::default();
        fill(
            pairs,
            &mut [
                ("sym", &mut p.sym),
                ("kind", &mut p.kind),
                ("repo", &mut p.repo),
                ("ref", &mut p.ref_name),
                ("in", &mut p.scope),
                ("cursor", &mut p.cursor),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `sym`, `kind`, `repo`, `ref`, `in`,
    /// `cursor`.
    pub fn url(&self) -> String {
        link_of(
            "/symbol",
            &[
                ("sym", &self.sym),
                ("kind", &self.kind),
                ("repo", &self.repo),
                ("ref", &self.ref_name),
                ("in", &self.scope),
                ("cursor", &self.cursor),
            ],
        )
    }

    /// The first page of the same search (no `cursor`).
    pub fn first_page(&self) -> SymbolParams {
        SymbolParams {
            cursor: None,
            ..self.clone()
        }
    }

    /// The page for `sym` of `kind` in `repo` at `rf` (verbatim).
    pub fn of(sym: &str, kind: &str, repo: &str, rf: Option<&str>) -> SymbolParams {
        SymbolParams {
            sym: Some(sym.to_string()),
            kind: (kind != "definitions").then(|| kind.to_string()),
            repo: Some(repo.to_string()),
            ref_name: rf.map(str::to_string),
            scope: None,
            cursor: None,
        }
    }
}

/// The file finder's parameters (design §17.2, §17.3), as the URL gave
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindParams {
    /// `q`: a file name fragment, or a path glob (verbatim).
    pub q: Option<String>,
    /// `repo`: only this repository, verbatim.
    pub repo: Option<String>,
    /// `ref`: only this ref, verbatim (absent: each default branch).
    pub ref_name: Option<String>,
    /// `k`, verbatim (the tool refuses a bad one).
    pub k: Option<String>,
}

impl FindParams {
    /// From decoded pairs: unknown names are ignored, empty values are
    /// absent, the first of a repeated name wins.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut p = FindParams::default();
        fill(
            pairs,
            &mut [
                ("q", &mut p.q),
                ("repo", &mut p.repo),
                ("ref", &mut p.ref_name),
                ("k", &mut p.k),
            ],
        );
        p
    }

    /// The page URL, in the fixed order `q`, `repo`, `ref`, `k`.
    pub fn url(&self) -> String {
        link_of(
            "/find",
            &[
                ("q", &self.q),
                ("repo", &self.repo),
                ("ref", &self.ref_name),
                ("k", &self.k),
            ],
        )
    }

    /// The finder scoped to `repo` (`None`: everywhere) at `rf` (verbatim;
    /// `None`: the default branch), with an empty box.
    pub fn scoped(repo: Option<&str>, rf: Option<&str>) -> FindParams {
        FindParams {
            repo: repo.map(str::to_string),
            ref_name: rf.map(str::to_string),
            ..Default::default()
        }
    }

    /// The same search with `k` doubled (at most [`MAX_K`]), or `None` when
    /// already at the maximum.
    pub fn more(&self, k_now: usize) -> Option<FindParams> {
        if k_now >= MAX_K {
            return None;
        }
        let mut m = self.clone();
        m.k = Some((k_now.saturating_mul(2)).min(MAX_K).to_string());
        Some(m)
    }
}

/// A `lines` value: `n` or `a-b` with `1 <= a <= b`, decimal digits only.
/// `None` for anything else.
pub fn parse_lines(s: &str) -> Option<(u64, u64)> {
    let num = |t: &str| {
        (!t.is_empty() && t.len() <= 12 && t.bytes().all(|b| b.is_ascii_digit()))
            .then(|| t.parse::<u64>().ok())
            .flatten()
            .filter(|n| *n >= 1)
    };
    match s.split_once('-') {
        None => num(s).map(|n| (n, n)),
        Some((a, b)) => {
            let (a, b) = (num(a)?, num(b)?);
            (a <= b).then_some((a, b))
        }
    }
}

/// Most bytes of a `return_to` value.
pub const MAX_RETURN_TO: usize = 2048;

/// Validate and rebuild a return URL (§5.6): at most 2,048 bytes, one
/// leading `/`, no backslash and no control character, a route of the
/// allowlist, and only that route's parameters, re-encoded in the fixed
/// order. Anything else is `/`. The value is never used as given.
pub fn return_to(s: &str) -> String {
    if s.len() > MAX_RETURN_TO
        || !s.starts_with('/')
        || s.starts_with("//")
        || s.contains('\\')
        || s.chars().any(char::is_control)
    {
        return "/".into();
    }
    let (path, query) = s.split_once('?').unwrap_or((s, ""));
    let Ok(pairs) = decode_query(query) else {
        return "/".into();
    };
    let rebuilt = match path {
        "/search" => SearchParams::from_pairs(&pairs).url(),
        "/file" => FileParams::from_pairs(&pairs).url(),
        "/repos" => ReposParams::from_pairs(&pairs).url(),
        "/tree" => TreeParams::from_pairs(&pairs).url(),
        "/compare" => CompareParams::from_pairs(&pairs).url(),
        "/symbol" => SymbolParams::from_pairs(&pairs).url(),
        "/find" => FindParams::from_pairs(&pairs).url(),
        "/explain" => SearchParams::from_pairs(&pairs).explain_url(),
        _ => return "/".into(),
    };
    // Re-encoding can lengthen the value (`{` becomes `%7B`); the result
    // is checked against the same cap, so `return_to` is idempotent and a
    // stored value never exceeds it (soak-fuzz finding W1).
    if rebuilt.len() > MAX_RETURN_TO {
        return "/".into();
    }
    rebuilt
}

/// The `Location` of a post-sign-in redirect for a return URL that
/// [`return_to`] already rebuilt: the URL itself, plus `#L<a>` when it is a
/// `/file` URL with a valid `lines=a[-b]` (web UI LOW B4).
/// The fragment never reaches the server, and a form POST does not carry
/// it, so it is put back from `lines`. `return_to` never stores one.
pub fn return_location(back: &str) -> String {
    let Some(query) = back.strip_prefix("/file?") else {
        return back.to_string();
    };
    let a = decode_query(query)
        .ok()
        .map(|pairs| FileParams::from_pairs(&pairs))
        .and_then(|p| p.lines)
        .and_then(|l| parse_lines(&l));
    match a {
        Some((a, _)) => format!("{back}#L{a}"),
        None => back.to_string(),
    }
}

/// The browser-facing origin (§5.8): `https://host[:port]`, or
/// `http://` on a loopback host. No path, query, fragment or userinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    origin: String,
    authority: String,
    secure: bool,
    port: u16,
}

impl PublicUrl {
    /// Parse and check a public URL.
    pub fn parse(s: &str) -> Result<PublicUrl, String> {
        let (scheme, rest) = s
            .split_once("://")
            .ok_or_else(|| format!("public URL {s:?}: expected scheme://host[:port]"))?;
        let secure = match scheme {
            "https" => true,
            "http" => false,
            _ => {
                return Err(format!(
                    "public URL {s:?}: the scheme must be http or https"
                ));
            }
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty()
            || authority.chars().any(|c| {
                matches!(c, '/' | '?' | '#' | '@' | '\\') || c.is_whitespace() || c.is_control()
            })
        {
            return Err(format!(
                "public URL {s:?}: only scheme://host[:port], no path, query, fragment or userinfo"
            ));
        }
        let (host, port) = split_host_port(authority)
            .ok_or_else(|| format!("public URL {s:?}: bad host or port"))?;
        let port = port.unwrap_or(if secure { 443 } else { 80 });
        if !secure && !is_loopback(host) {
            return Err(format!(
                "public URL {s:?}: plain http is only allowed on a loopback host"
            ));
        }
        Ok(PublicUrl {
            origin: format!("{scheme}://{authority}"),
            authority: authority.to_string(),
            secure,
            port,
        })
    }

    /// `scheme://authority`, what a browser sends as `Origin`.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// `host[:port]`, what a browser sends as `Host`.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// R125: whether `host` (a `Host` header value) is another loopback
    /// name for this URL's own address: this URL is on a loopback host, and
    /// `host` is a loopback name or address with this URL's port written
    /// out, but not this URL's authority. `localhost:8765` against
    /// `http://127.0.0.1:8765`. Used only to word the refusal; it admits
    /// nothing.
    pub fn is_loopback_alias(&self, host: &str) -> bool {
        let Some((mine, _)) = split_host_port(&self.authority) else {
            return false;
        };
        let Some((h, Some(p))) = split_host_port(host) else {
            return false;
        };
        is_loopback(mine) && is_loopback(h) && p == self.port && host != self.authority
    }

    /// R159: whether a page `GET`/`HEAD` whose `Host` header is `host` is
    /// redirected to this URL: this URL is on a loopback host, `host` names
    /// `localhost` (any case) on this URL's port (written out, or left out
    /// when this URL's port is its scheme's default), and this URL's host
    /// is not `localhost` itself: compared as (name in any case, port
    /// written out or default), `host` is then this URL's own origin, so a
    /// redirect would loop (`http://localhost:80` against `Host:
    /// localhost`). Only the decision; the
    /// `Location` comes from [`PublicUrl::origin`], never from `host`.
    pub fn localhost_redirects(&self, host: &str) -> bool {
        let Some((mine, _)) = split_host_port(&self.authority) else {
            return false;
        };
        let Some((h, p)) = split_host_port(host) else {
            return false;
        };
        let default = if self.secure { 443 } else { 80 };
        is_loopback(mine)
            && h.eq_ignore_ascii_case("localhost")
            && p.unwrap_or(default) == self.port
            && !h.eq_ignore_ascii_case(mine)
    }

    /// https.
    pub fn secure(&self) -> bool {
        self.secure
    }

    /// The port (explicit, or the scheme's default).
    pub fn port(&self) -> u16 {
        self.port
    }
}

fn split_host_port(a: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = a.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?),
        };
        (h, port)
    } else {
        match a.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (a, None),
        }
    };
    if host.is_empty() || host.contains(':') && !a.starts_with('[') {
        return None;
    }
    let port = match port {
        None => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            Some(p.parse::<u16>().ok().filter(|n| *n != 0)?)
        }
        Some(_) => return None,
    };
    Some((host, port))
}

fn is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// base64url without padding.
pub fn b64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for ch in b.chunks(3) {
        let n = (u32::from(ch[0]) << 16)
            | (u32::from(*ch.get(1).unwrap_or(&0)) << 8)
            | u32::from(*ch.get(2).unwrap_or(&0));
        for i in 0..=ch.len() {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Strict base64url without padding: the canonical encoding only.
pub fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    };
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for ch in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, &c) in ch.iter().enumerate() {
            n |= u32::from(val(c)?) << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..ch.len()]);
    }
    // Canonical only: re-encoding gives the input back.
    (b64url(&out) == s).then_some(out)
}

/// Whether the query names `ref` with an empty value: what the ref
/// switcher sends for the default branch (design §15.2). The page answers
/// with a 303 to its canonical URL, which has no `ref`, so the default
/// view has one address whichever way it was reached. A named ref, the
/// default's own name included, keeps its meaning.
pub fn empty_ref(pairs: &[(String, String)]) -> bool {
    pairs.iter().any(|(k, v)| k == "ref" && v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_round_trip_and_refusals() {
        for s in ["", "a b", "x/y?z=1&w", "ü€𝄞", "%", "+", "~-._"] {
            assert_eq!(decode_component(&encode_component(s)).unwrap(), s);
        }
        for bad in ["%", "%4", "%zz", "%C3", "%FF", "a%2"] {
            assert_eq!(decode_component(bad), Err(BadQuery), "{bad}");
        }
        assert_eq!(
            decode_query("q=a+b&&refs=&k").unwrap(),
            vec![
                ("q".to_string(), "a b".to_string()),
                ("refs".into(), "".into()),
                ("k".into(), "".into())
            ]
        );
    }

    #[test]
    fn search_params_fixed_order_and_empty_fields() {
        let p = SearchParams::from_pairs(
            &decode_query("lpf=all&refs=refs%2Fheads%2Fmain&zz=1&q=foo&refs=&k=10&q=bar").unwrap(),
        );
        assert_eq!(p.q.as_deref(), Some("foo"));
        assert_eq!(p.refs, vec!["refs/heads/main".to_string()]);
        assert_eq!(
            p.url(),
            "/search?q=foo&k=10&refs=refs%2Fheads%2Fmain&lpf=all"
        );
        assert_eq!(p.more(10).unwrap().k.as_deref(), Some("20"));
        assert_eq!(p.more(9000).unwrap().k.as_deref(), Some("10000"));
        assert!(p.more(MAX_K).is_none());
    }

    #[test]
    fn return_to_rebuilds_or_falls_back() {
        for bad in [
            "//evil.test",
            "/\\evil.test",
            "https://evil.test",
            "/login",
            "/v1/tools/x",
            "/search\n",
            "/search?q=%zz",
            "",
            "search",
        ] {
            assert_eq!(return_to(bad), "/", "{bad:?}");
        }
        assert_eq!(return_to(&format!("/search?q={}", "a".repeat(3000))), "/");
        assert_eq!(
            return_to("/search?lpf=all&x=1&q=a%20b"),
            "/search?q=a+b&lpf=all"
        );
        assert_eq!(return_to("/"), "/");
        assert_eq!(
            return_to("/file?lines=3-4&x=1&path=a%2Fb.go&repo=r&at=AB&ref=&from=2&repo=s"),
            "/file?repo=r&path=a%2Fb.go&at=AB&lines=3-4&from=2"
        );
        assert_eq!(
            return_to("/repos?after=b%2Fc&zz=1&q=x+y&host=&q=z"),
            "/repos?q=x+y&after=b%2Fc"
        );
        assert_eq!(
            return_to("/tree?path=src&x=1&ref=&repo=r%2Fs&repo=t"),
            "/tree?repo=r%2Fs&path=src"
        );
        // The history pages are routed only when history is served, and
        // `return_to` cannot see the tool set: like `/history` and
        // `/blame`, the commit pages are not on the allowlist, so a return
        // URL never depends on whether history is on.
        for history in [
            "/commits?repo=a%2Fb&after=x",
            "/commit?repo=r&commit=id&patch=true&cursor=c",
            "/history?repo=r&path=p",
            "/blame?repo=r&path=p",
        ] {
            assert_eq!(return_to(history), "/", "{history}");
        }
        assert_eq!(return_to("/tree/"), "/");
        assert_eq!(return_to("/repos/x"), "/");
    }

    #[test]
    fn find_and_explain_params_fixed_order() {
        let p = FindParams::from_pairs(
            &decode_query("k=5&zz=1&ref=main&q=a%2Ab&repo=r%2Fs&q=x&repo=").unwrap(),
        );
        assert_eq!(p.url(), "/find?q=a%2Ab&repo=r%2Fs&ref=main&k=5");
        assert_eq!(p.more(100).unwrap().k.as_deref(), Some("200"));
        assert!(p.more(MAX_K).is_none());
        assert_eq!(FindParams::scoped(Some("r"), None).url(), "/find?repo=r");
        let s = SearchParams::from_pairs(&decode_query("ctx=0&q=x&refs=a&dir=d&repo=r").unwrap());
        assert_eq!(s.explain_url(), "/explain?q=x&repo=r&dir=d&refs=a&ctx=0");
        assert_eq!(
            return_to("/find?k=2&jump=3&q=x&ref=&repo=r"),
            "/find?q=x&repo=r&k=2"
        );
        assert_eq!(return_to("/explain?zz=1&refs=a&q=x"), "/explain?q=x&refs=a");
        assert_eq!(return_to("/find/"), "/");
        assert_eq!(return_to("/explain/x"), "/");
    }

    #[test]
    fn return_to_output_respects_the_cap() {
        // A value under the cap whose re-encoding is over it (soak-fuzz
        // W1): `/`, and `return_to` stays idempotent.
        let s = format!("/search?q={}", "{".repeat(MAX_RETURN_TO - 20));
        assert!(s.len() <= MAX_RETURN_TO);
        assert_eq!(return_to(&s), "/");
        let ok = format!("/search?q={}", "a".repeat(100));
        assert_eq!(return_to(&return_to(&ok)), return_to(&ok));
    }

    #[test]
    fn return_location_restores_the_line_fragment() {
        let f = "/file?repo=r&path=a.go&lines=4-19";
        assert_eq!(return_location(f), format!("{f}#L4"));
        assert_eq!(
            return_location("/file?repo=r&path=a.go&lines=7"),
            "/file?repo=r&path=a.go&lines=7#L7"
        );
        for same in [
            "/",
            "/file?repo=r&path=a.go",
            "/file?repo=r&path=a.go&from=3",
            "/search?q=lines%3D4",
        ] {
            assert_eq!(return_location(same), same);
        }
        // A rebuilt URL never carries a bad `lines`, but the function
        // does not trust that.
        assert_eq!(
            return_location("/file?repo=r&lines=3-2"),
            "/file?repo=r&lines=3-2"
        );
    }

    #[test]
    fn lines_values() {
        assert_eq!(parse_lines("7"), Some((7, 7)));
        assert_eq!(parse_lines("10-20"), Some((10, 20)));
        assert_eq!(parse_lines("5-5"), Some((5, 5)));
        for bad in [
            "",
            "0",
            "0-3",
            "3-2",
            "-3",
            "3-",
            "a",
            "1-2-3",
            "+1",
            " 1",
            "9999999999999",
        ] {
            assert_eq!(parse_lines(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn public_urls() {
        let u = PublicUrl::parse("http://127.0.0.1:8765").unwrap();
        assert_eq!(
            (u.origin(), u.authority(), u.secure(), u.port()),
            ("http://127.0.0.1:8765", "127.0.0.1:8765", false, 8765)
        );
        let u = PublicUrl::parse("https://code.example.test/").unwrap();
        assert_eq!((u.origin(), u.port()), ("https://code.example.test", 443));
        assert!(PublicUrl::parse("http://[::1]:9000").is_ok());
        assert!(PublicUrl::parse("http://localhost:9000").is_ok());
        for bad in [
            "http://code.example.test",
            "http://10.0.0.1:80",
            "https://a.test/path",
            "https://u@a.test",
            "https://a.test?x",
            "https://a.test#f",
            "ftp://a.test",
            "https://",
            "https://a.test:0",
            "https://a.test:99999",
            "https://a.test:x",
            "127.0.0.1:80",
        ] {
            assert!(PublicUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn base64url() {
        for n in 0..70u8 {
            let v: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(b64url_decode(&b64url(&v)).unwrap(), v);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert!(b64url_decode("-_9").is_none(), "non-canonical tail bits");
        assert!(b64url_decode("a").is_none());
        assert!(b64url_decode("a=").is_none());
    }
}
