//! The advertisement reader (design §6.2): `git ls-remote --symref` over
//! hardened git, parsed into [`RefTip`]s with OIDs and peeled tags.
//!
//! The corpus lane's `mirror::advertise` keeps ref names only, which cannot
//! drive a tip diff, so this reader is separate (merge item M5 proposes
//! sharing it).
//!
//! Output is untrusted (K17). Caps bound the bytes kept, the ref count and
//! name lengths. A cap hit is all or nothing for the advertisement (R49):
//! the refs the store knows keep updating, every new ref is dropped and
//! the repo is marked (`repo_sync_hold` cause [`crate::store::SYNC_HOLD_REF_CAP`]).
//! Names that are not UTF-8, too long or hold a control byte are counted
//! (`unnameable`); other invalid ref names are recorded as dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::error::HostError;
use crate::gitx::{GitCred, GitOptions, check_url, exit_text, git_failure, kill_group};
use crate::host::GitRemote;
use crate::model::{DropReason, Oid, RefTip, has_control_byte, valid_ref_name};

/// Input caps for one advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdvertCaps {
    pub max_bytes: u64,
    pub max_refs: usize,
    pub max_name: usize,
}

impl Default for AdvertCaps {
    fn default() -> Self {
        Self {
            max_bytes: 64 << 20,
            max_refs: 500_000,
            max_name: 1024,
        }
    }
}

/// A parsed advertisement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advertisement {
    /// Target of the `HEAD` symref, when it points into `refs/heads/`.
    pub head: Option<String>,
    /// Heads and tags, sorted by name, unique.
    pub tips: Vec<RefTip>,
    /// Heads/tags whose names are not valid ref names (recorded, S5).
    /// Never holds a control byte (those are `unnameable`).
    pub invalid: Vec<(String, DropReason)>,
    /// Branches and tags dropped because the name was not UTF-8, over
    /// `max_name` or held a control byte (R19). They cannot be named
    /// safely, so they are only counted: one per ref, never its peeled
    /// `^{}` line or a ref outside `refs/heads/` and `refs/tags/`. R117
    /// stores the count (`repo_unnameable`) and tells it, never a name,
    /// only to a reader of the whole repo: the advertisement spans refs
    /// some readers cannot see.
    pub unnameable: u32,
    /// Negotiated protocol version from git's trace2 output, when known.
    pub protocol_version: Option<u8>,
    /// A cap was exceeded (R49): `tips` and `invalid` hold the known refs
    /// and the advertised HEAD's target only; every other advertised ref
    /// was dropped unrecorded.
    pub over_cap: bool,
}

/// Reads a remote's advertisement. A trait so tests can inject faults.
///
/// `known` names the refs the store holds a tip for. Over a cap (R49), the
/// advertisement keeps those and the advertised HEAD's target, and drops
/// every other ref
/// ([`Advertisement::over_cap`]). Drop records are not known refs: they
/// are never pruned, so their lines would have no bound.
pub trait Advertiser: Send + Sync {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError>;
}

/// Parse `ls-remote --symref` output held in memory
/// ([`parse_ls_remote_stream`]).
pub fn parse_ls_remote(
    out: &[u8],
    caps: &AdvertCaps,
    known: &BTreeSet<String>,
) -> Result<Advertisement, HostError> {
    parse_ls_remote_stream(out, caps, known)
}

/// What the parser holds for one group of refs (known or new).
#[derive(Default)]
struct Held {
    tips: BTreeMap<String, (Oid, Option<Oid>)>,
    /// Peeled `^{}` lines of tags, one per name: a second one is a
    /// protocol error on arrival, so a host repeating a known tag's line
    /// cannot grow this (R49 review M1).
    peeled: BTreeMap<String, Oid>,
    /// Invalid names, each once: a repeated line adds nothing (final
    /// review L-3).
    invalid: BTreeSet<(String, DropReason)>,
}

impl Held {
    /// Move `name`'s tip and peeled line from `self` into `to`.
    fn move_to(&mut self, name: &str, to: &mut Held) -> Result<(), HostError> {
        if let Some(v) = self.tips.remove(name)
            && to.tips.insert(name.to_string(), v).is_some()
        {
            return Err(twice("advertised"));
        }
        if let Some(v) = self.peeled.remove(name)
            && to.peeled.insert(name.to_string(), v).is_some()
        {
            return Err(twice("peeled"));
        }
        Ok(())
    }

    /// Merge the new refs `other` into `self` (the kept ones) at the end
    /// of an advertisement under both caps. A name in both is a protocol
    /// error that names no ref (R19). Routing makes it unreachable from
    /// [`parse_line`] today (a name goes to one group only); kept as a
    /// check.
    fn absorb(&mut self, other: Held) -> Result<(), HostError> {
        for (n, v) in other.tips {
            if self.tips.insert(n, v).is_some() {
                return Err(twice("advertised"));
            }
        }
        for (n, v) in other.peeled {
            if self.peeled.insert(n, v).is_some() {
                return Err(twice("peeled"));
            }
        }
        self.invalid.extend(other.invalid);
        Ok(())
    }
}

/// Parse `ls-remote --symref` output as it streams (R49).
///
/// The caps decide **all or nothing** for the whole advertisement, never
/// ref by ref, because the stream holds refs a reader may not see (Gerrit
/// per-ref ACLs): which refs survive must not depend on how many hidden
/// refs sort before a visible one.
/// - Every head or tag line counts against `max_refs` (peeled `^{}` lines
///   included) and every byte against `max_bytes`, kept or not.
/// - Lines of refs in `known` (the store's tips) are always kept, and so
///   are the lines of the advertised `HEAD` symref's target (one ref the
///   host chooses, so what survives still does not depend on hidden refs;
///   R49 review M2: a default-branch rename over the cap must not leave
///   the stored default naming a deleted ref). Other refs' lines are kept
///   only while both totals are under the caps; **the moment either cap
///   is exceeded they are freed**, and later ones are counted and
///   discarded.
/// - The `ref: X\tHEAD` line comes first in `ls-remote --symref` output.
///   If it ever came later, `X` is moved to the kept refs when it is
///   still held; if it was already freed it stays dropped, and reconcile
///   then does not follow `HEAD` to a ref it does not hold.
/// - Peeled lines of heads are discarded on arrival; a tag's second
///   peeled line is a protocol error on arrival.
/// - Under both caps at the end: every ref, as before. Over: the known
///   refs and `over_cap`; every new ref **except the advertised HEAD's
///   target** is dropped, wherever it was. A first sync over a cap (no
///   stored refs) therefore keeps exactly HEAD's target.
///
/// Memory: new-ref lines are a prefix of the counted bytes (at most
/// `max_bytes`); known refs' lines fitted under `max_bytes` when the
/// store admitted them; one line buffer of at most `max_name + 128` bytes
/// (a longer line is drained in chunks and counted as unnameable).
pub fn parse_ls_remote_stream(
    mut r: impl BufRead,
    caps: &AdvertCaps,
    known: &BTreeSet<String>,
) -> Result<Advertisement, HostError> {
    // A ref line is an oid (at most 64 hex digits), a tab and a name of at
    // most `max_name` plus a peeled line's 3-byte `^{}` suffix; 128 leaves
    // room for all three.
    let line_max = caps.max_name.saturating_add(128);
    let mut adv = Advertisement::default();
    let mut kept = Held::default();
    let mut new = Held::default();
    let mut over = false;
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut line: Vec<u8> = Vec::with_capacity(line_max.min(4096));
    let mut overlong = false;
    // R117: of a drained line, whether it names a branch or tag (from its
    // first bytes) and its last three bytes (a peeled `^{}` line).
    let mut overlong_ref = false;
    let mut tail: Vec<u8> = Vec::with_capacity(6);
    let go_over = |new: &mut Held, over: &mut bool| {
        if !*over {
            *over = true;
            *new = Held::default();
        }
    };
    loop {
        let buf = r.fill_buf().map_err(|e| HostError::Transient {
            detail: format!("reading ls-remote: {e}"),
        })?;
        if buf.is_empty() {
            break;
        }
        let (chunk, done, used) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (&buf[..i], true, i + 1),
            None => (buf, false, buf.len()),
        };
        if !overlong {
            if line.len() + chunk.len() > line_max {
                overlong = true;
                // An oid is at most 64 hex digits, and `line_max` is over
                // 128, so the tab and the name's prefix are in reach.
                let start = || line.iter().chain(chunk.iter()).take(256);
                overlong_ref = start().position(|b| *b == b'\t').is_some_and(|t| {
                    let pre: Vec<u8> = start().skip(t + 1).take(11).copied().collect();
                    pre.starts_with(b"refs/heads/") || pre.starts_with(b"refs/tags/")
                });
                tail.clear();
                tail.extend_from_slice(&line);
                line.clear();
            }
            if !overlong {
                line.extend_from_slice(chunk);
            }
        }
        if overlong {
            tail.extend_from_slice(&chunk[chunk.len().saturating_sub(3)..]);
            let cut = tail.len().saturating_sub(3);
            tail.drain(..cut);
        }
        r.consume(used);
        bytes = bytes.saturating_add(used as u64);
        if bytes > caps.max_bytes {
            go_over(&mut new, &mut over);
        }
        if done {
            if overlong {
                if overlong_ref && !tail.ends_with(b"^{}") {
                    adv.unnameable += 1;
                }
            } else {
                parse_line(
                    &line, caps, known, &mut adv, &mut kept, &mut new, &mut over, &mut count,
                )?;
            }
            line.clear();
            overlong = false;
        }
    }
    if overlong {
        if overlong_ref && !tail.ends_with(b"^{}") {
            adv.unnameable += 1;
        }
    } else if !line.is_empty() {
        parse_line(
            &line, caps, known, &mut adv, &mut kept, &mut new, &mut over, &mut count,
        )?;
    }
    adv.over_cap = over;
    if !over {
        kept.absorb(new)?;
    }
    let Held {
        mut tips,
        peeled,
        invalid,
    } = kept;
    for (name, oid) in peeled {
        if let Some(slot) = tips.get_mut(&name) {
            slot.1 = Some(oid);
        }
    }
    adv.invalid = invalid.into_iter().collect();
    adv.tips = tips
        .into_iter()
        .map(|(name, (oid, peeled))| RefTip { name, oid, peeled })
        .collect();
    Ok(adv)
}

/// R117: does an advertised name that cannot be stored count as an
/// unnameable ref? A branch or a tag, and not a tag's peeled `^{}` line
/// (the tag's own line is the ref).
fn names_a_branch_or_tag(name: &[u8]) -> bool {
    (name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/")) && !name.ends_with(b"^{}")
}

#[allow(clippy::too_many_arguments)]
fn parse_line(
    raw: &[u8],
    caps: &AdvertCaps,
    known: &BTreeSet<String>,
    adv: &mut Advertisement,
    kept: &mut Held,
    new: &mut Held,
    over: &mut bool,
    count: &mut usize,
) -> Result<(), HostError> {
    let proto = |detail: String| HostError::Protocol { detail };
    if raw.is_empty() {
        return Ok(());
    }
    let Ok(line) = std::str::from_utf8(raw) else {
        // R117: counted only when it names a branch or tag (not its
        // peeled line), so the count is of refs.
        if raw
            .iter()
            .position(|b| *b == b'\t')
            .is_some_and(|t| names_a_branch_or_tag(&raw[t + 1..]))
        {
            adv.unnameable += 1;
        }
        return Ok(());
    };
    if let Some(rest) = line.strip_prefix("ref: ") {
        let (target, name) = rest
            .split_once('\t')
            .ok_or_else(|| proto(format!("malformed symref line ({} bytes)", line.len())))?;
        if name == "HEAD" && target.starts_with("refs/heads/") && valid_ref_name(target) {
            if adv.head.is_some() {
                return Err(proto("HEAD symref advertised twice".into()));
            }
            adv.head = Some(target.to_string());
            // Out of the usual order (the target's line came first): keep
            // it if it is still held.
            if !known.contains(target) {
                new.move_to(target, kept)?;
            }
        }
        return Ok(());
    }
    let (oid, name) = line
        .split_once('\t')
        .ok_or_else(|| proto(format!("malformed ref line ({} bytes)", line.len())))?;
    let oid = Oid::new(oid).map_err(|_| proto("malformed object id".into()))?;
    // A peeled `^{}` line is judged by its tag's name (R117 review L4):
    // a tag kept at up to `max_name` bytes keeps its peeled commit, so it
    // is never left resolving to the tag object.
    if name.strip_suffix("^{}").map_or(name.len(), str::len) > caps.max_name {
        if names_a_branch_or_tag(name.as_bytes()) {
            adv.unnameable += 1;
        }
        return Ok(());
    }
    if name == "HEAD" {
        return Ok(());
    }
    let (base, is_peeled) = match name.strip_suffix("^{}") {
        Some(b) => (b, true),
        None => (name, false),
    };
    // We ask for heads and tags only; a server may send more (G1).
    if !(base.starts_with("refs/heads/") || base.starts_with("refs/tags/")) {
        return Ok(());
    }
    *count += 1;
    if *count > caps.max_refs && !*over {
        *over = true;
        *new = Held::default();
    }
    // R19: a name with a control byte is never a git ref name (git
    // check-ref-format refuses them), only a broken or hostile server's.
    // It is counted with the unnameable lines and kept nowhere: no store
    // row, log line or error carries it (its raw bytes would reach a
    // terminal or a reader that cannot see the ref). Checked before the
    // peeled branch so it never reaches a `peeled` map either; its line
    // still counted against `max_refs` above.
    if has_control_byte(base) {
        if !is_peeled {
            adv.unnameable += 1;
        }
        return Ok(());
    }
    // A head has no peeled form worth keeping: discard its `^{}` line at
    // once, so repeating it cannot grow anything (review M1).
    if is_peeled && base.starts_with("refs/heads/") {
        return Ok(());
    }
    let is_known = known.contains(base) || adv.head.as_deref() == Some(base);
    if !is_known && *over {
        return Ok(());
    }
    let h = if is_known { kept } else { new };
    if is_peeled {
        if h.peeled.insert(base.to_string(), oid).is_some() {
            return Err(twice("peeled"));
        }
        return Ok(());
    }
    if !valid_ref_name(base) {
        h.invalid
            .insert((base.to_string(), DropReason::InvalidName));
        return Ok(());
    }
    if h.tips.insert(base.to_string(), (oid, None)).is_some() {
        return Err(twice("advertised"));
    }
    Ok(())
}

/// A ref repeated in the advertisement. The name is left out (R19): the
/// message reaches logs and the schedule row, and the ref may be one some
/// readers cannot see.
fn twice(what: &str) -> HostError {
    HostError::Protocol {
        detail: format!("a ref was {what} twice"),
    }
}

/// Extract `transfer/negotiated-version` from a trace2 event file.
fn negotiated_version(trace: &[u8]) -> Option<u8> {
    let text = std::str::from_utf8(trace).ok()?;
    text.lines().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v.get("category")?.as_str()? == "transfer"
            && v.get("key")?.as_str()? == "negotiated-version")
            .then(|| v.get("value")?.as_str()?.parse().ok())
            .flatten()
    })
}

/// The default [`Advertiser`]: `git -c protocol.version=2 ls-remote
/// --symref -- <url> HEAD refs/heads/* refs/tags/*`.
#[derive(Debug, Clone)]
pub struct GitAdvertiser {
    pub opts: GitOptions,
    pub caps: AdvertCaps,
}

impl Advertiser for GitAdvertiser {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        check_url(&remote.url, &self.opts)?;
        let transient = |d: String| HostError::Transient {
            detail: cred.scrub(&d),
        };
        let trace = self
            .opts
            .scratch_file("trace2")
            .map_err(|e| transient(format!("scratch dir: {e}")))?;
        let mut cmd = self.opts.git();
        cmd.args(["-c", "protocol.version=2", "ls-remote", "--symref", "--"])
            .arg(&remote.url)
            .args(["HEAD", "refs/heads/*", "refs/tags/*"])
            .envs(cred.env(&remote.url))
            // Event output only: never packet tracing (it would log
            // credentials).
            .env("GIT_TRACE2_EVENT", &trace)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Its own process group, so a timeout kill takes git's transport
        // helper (git-remote-https) too.
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let deadline = Instant::now() + self.opts.advertise_timeout;
        let mut child = cmd
            .spawn()
            .map_err(|e| transient(format!("spawn git ls-remote: {e}")))?;
        let stderr = child.stderr.take().expect("piped");
        let err_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.take(64 << 10).read_to_end(&mut buf);
            buf
        });
        let stdout = child.stdout.take().expect("piped");
        // Parsed as it streams (R49): no cap fails the advertisement, and
        // what is held stays bounded (see [`parse_ls_remote_stream`]).
        let caps = self.caps;
        // Shared with the parse thread, not copied (R49 review L3).
        let known = std::sync::Arc::clone(known);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::io::BufReader::with_capacity(64 << 10, stdout);
            let _ = tx.send(parse_ls_remote_stream(r, &caps, &known));
        });
        let timed_out = |child: &mut std::process::Child| {
            kill_group(child);
            let _ = std::fs::remove_file(&trace);
            transient(format!(
                "ls-remote timed out after {:?}",
                self.opts.advertise_timeout
            ))
        };
        let parsed = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(r) => r,
            Err(_) => return Err(timed_out(&mut child)),
        };
        let mut adv = match parsed {
            Ok(a) => a,
            Err(e) => {
                kill_group(&mut child);
                let _ = std::fs::remove_file(&trace);
                return Err(match e {
                    HostError::Transient { detail } => transient(detail),
                    e => e,
                });
            }
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if Instant::now() >= deadline => return Err(timed_out(&mut child)),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    kill_group(&mut child);
                    return Err(transient(format!("wait ls-remote: {e}")));
                }
            }
        };
        let err = err_reader.join().unwrap_or_default();
        let trace_bytes = std::fs::read(&trace).unwrap_or_default();
        let _ = std::fs::remove_file(&trace);
        if !status.success() {
            // R77: a fixed, classified detail; ls-remote's stderr (up to
            // 64 KiB of the server's own text) is dropped here.
            return Err(git_failure(
                "git ls-remote",
                &exit_text(status),
                &String::from_utf8_lossy(&err),
            ));
        }
        adv.protocol_version = negotiated_version(&trace_bytes);
        Ok(adv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(c: char) -> String {
        std::iter::repeat_n(c, 40).collect()
    }

    fn none() -> BTreeSet<String> {
        BTreeSet::new()
    }

    fn names(adv: &Advertisement) -> Vec<&str> {
        adv.tips.iter().map(|t| t.name.as_str()).collect()
    }

    /// Parse through a tiny buffer, so lines straddle every read boundary.
    fn parse_small(out: &[u8], caps: &AdvertCaps, known: &[&str]) -> Advertisement {
        let known: BTreeSet<String> = known.iter().map(|s| s.to_string()).collect();
        let whole = parse_ls_remote(out, caps, &known).unwrap();
        for cap in [1, 7, 64] {
            let r = std::io::BufReader::with_capacity(cap, out);
            assert_eq!(
                parse_ls_remote_stream(r, caps, &known).unwrap(),
                whole,
                "buffer {cap}"
            );
        }
        whole
    }

    /// R49: over either cap the whole advertisement is cut to the known
    /// refs, wherever they sit in the stream; every unknown ref drops,
    /// including ones before the line that crossed the cap. Under both
    /// caps nothing changes.
    #[test]
    fn over_a_cap_keeps_known_refs_and_drops_every_new_one() {
        let line = |c: char, n: &str| format!("{}\t{n}\n", o(c));
        let mut out = String::from("ref: refs/heads/main\tHEAD\n");
        out += &line('a', "HEAD");
        out += &line('b', "refs/heads/aa-new");
        out += &line('c', "refs/heads/main");
        for i in 0..5 {
            out += &line('d', &format!("refs/heads/m-hidden-{i}"));
        }
        out += &line('e', "refs/tags/v1");
        out += &line('f', "refs/tags/v1^{}");
        out += &line('1', "refs/heads/z-new");
        out += &line('2', "refs/heads/a..b");
        out += &line('3', "refs/heads/zz-known");
        let known = ["refs/heads/main", "refs/tags/v1", "refs/heads/zz-known"];
        let under = parse_small(out.as_bytes(), &AdvertCaps::default(), &known);
        assert!(!under.over_cap);
        assert_eq!(under.tips.len(), 10);
        assert_eq!(under.invalid.len(), 1);
        let over_refs = AdvertCaps {
            max_refs: 6,
            ..AdvertCaps::default()
        };
        let over_bytes = AdvertCaps {
            max_bytes: 300,
            ..AdvertCaps::default()
        };
        for caps in [over_refs, over_bytes] {
            let adv = parse_small(out.as_bytes(), &caps, &known);
            assert!(adv.over_cap, "{caps:?}");
            assert_eq!(adv.head.as_deref(), Some("refs/heads/main"));
            assert_eq!(
                names(&adv),
                ["refs/heads/main", "refs/heads/zz-known", "refs/tags/v1"],
                "{caps:?}"
            );
            assert_eq!(adv.tips[2].peeled.as_ref().unwrap().as_str(), o('f'));
            // An unknown invalid name is a new ref too: not recorded.
            assert!(adv.invalid.is_empty(), "{caps:?}");
        }
        // No stored refs over a cap: only HEAD's target (review M2), still
        // not an error.
        let adv = parse_small(out.as_bytes(), &over_refs, &[]);
        assert!(adv.over_cap, "{adv:?}");
        assert_eq!(names(&adv), ["refs/heads/main"]);
    }

    /// R49 review M1: a host repeating a tag's peeled line errors on the
    /// second one, known or new, over the cap or not; a head's peeled
    /// lines are discarded on arrival. Nothing grows with the repeats.
    #[test]
    fn repeated_peeled_lines_error_or_are_discarded() {
        let line = |c: char, n: &str| format!("{}\t{n}\n", o(c));
        let mut base = line('a', "refs/heads/main");
        base += &line('b', "refs/tags/v1");
        for caps in [
            AdvertCaps::default(),
            AdvertCaps {
                max_refs: 1,
                ..AdvertCaps::default()
            },
        ] {
            for known in [&["refs/tags/v1"][..], &[]] {
                let known: BTreeSet<String> = known.iter().map(|s| s.to_string()).collect();
                let mut out = base.clone();
                for _ in 0..10_000 {
                    out += &line('c', "refs/tags/v1^{}");
                }
                let r = parse_ls_remote(out.as_bytes(), &caps, &known);
                let over_and_new = caps.max_refs == 1 && known.is_empty();
                if over_and_new {
                    // Discarded on arrival: an unknown ref over the cap.
                    assert!(r.unwrap().tips.is_empty());
                } else {
                    assert!(
                        matches!(r, Err(HostError::Protocol { .. })),
                        "{caps:?} {known:?}: {r:?}"
                    );
                }
            }
        }
        let mut out = base.clone();
        for _ in 0..10_000 {
            out += &line('c', "refs/heads/main^{}");
        }
        let known: BTreeSet<String> = ["refs/heads/main".to_string()].into();
        let adv = parse_ls_remote(out.as_bytes(), &AdvertCaps::default(), &known).unwrap();
        assert_eq!(names(&adv), ["refs/heads/main", "refs/tags/v1"]);
        assert!(adv.tips.iter().all(|t| t.peeled.is_none()));
    }

    /// R49 review M2: over a cap the advertised HEAD's target is kept like
    /// a known ref, wherever its line sorts. If the symref line came after
    /// the target's own line (not git's order), the target is kept only
    /// if it was still held when the symref arrived.
    #[test]
    fn over_a_cap_the_head_target_is_kept() {
        let line = |c: char, n: &str| format!("{}\t{n}\n", o(c));
        let caps = AdvertCaps {
            max_refs: 2,
            ..AdvertCaps::default()
        };
        let known = ["refs/heads/master"];
        // Git's order: the symref first.
        let mut out = String::from("ref: refs/heads/main\tHEAD\n");
        out += &line('a', "HEAD");
        out += &line('b', "refs/heads/aa-hidden");
        out += &line('c', "refs/heads/bb-hidden");
        out += &line('d', "refs/heads/main");
        out += &line('e', "refs/heads/master");
        let adv = parse_small(out.as_bytes(), &caps, &known);
        assert!(adv.over_cap);
        assert_eq!(adv.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(names(&adv), ["refs/heads/main", "refs/heads/master"]);
        // Out of order, target still held when the symref arrives: kept.
        let mut out = line('d', "refs/heads/main");
        out += "ref: refs/heads/main\tHEAD\n";
        out += &line('b', "refs/heads/aa-hidden");
        out += &line('c', "refs/heads/bb-hidden");
        out += &line('e', "refs/heads/master");
        let adv = parse_small(out.as_bytes(), &caps, &known);
        assert!(adv.over_cap);
        assert_eq!(names(&adv), ["refs/heads/main", "refs/heads/master"]);
        // Out of order, already freed by the cap: dropped (reconcile then
        // does not follow HEAD to it).
        let mut out = line('b', "refs/heads/aa-hidden");
        out += &line('c', "refs/heads/bb-hidden");
        out += &line('d', "refs/heads/main");
        out += "ref: refs/heads/main\tHEAD\n";
        out += &line('e', "refs/heads/master");
        let adv = parse_small(out.as_bytes(), &caps, &known);
        assert!(adv.over_cap);
        assert_eq!(adv.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(names(&adv), ["refs/heads/master"]);
        // A second HEAD symref is a protocol error.
        let two = "ref: refs/heads/a\tHEAD\nref: refs/heads/b\tHEAD\n";
        assert!(parse_ls_remote(two.as_bytes(), &caps, &none()).is_err());
    }

    /// Final review L-3: an invalid name repeated in the stream is held
    /// once, known or new.
    #[test]
    fn a_repeated_invalid_name_is_held_once() {
        let mut out = String::new();
        for _ in 0..1000 {
            out += &format!("{}\trefs/heads/a..b\n", o('a'));
        }
        for known in [&[][..], &["refs/heads/a..b"][..]] {
            let adv = parse_small(out.as_bytes(), &AdvertCaps::default(), known);
            assert_eq!(
                adv.invalid,
                vec![("refs/heads/a..b".to_string(), DropReason::InvalidName)]
            );
        }
    }

    /// R49 review L4: exactly at a cap is not over it, for both caps.
    #[test]
    fn exactly_at_a_cap_is_not_over() {
        let out: String = (0..4)
            .map(|i| format!("{}\trefs/heads/b{i}\n", o('a')))
            .collect();
        let at_refs = AdvertCaps {
            max_refs: 4,
            ..AdvertCaps::default()
        };
        let adv = parse_small(out.as_bytes(), &at_refs, &[]);
        assert!(!adv.over_cap && adv.tips.len() == 4, "{adv:?}");
        let at_bytes = AdvertCaps {
            max_bytes: out.len() as u64,
            ..AdvertCaps::default()
        };
        let adv = parse_small(out.as_bytes(), &at_bytes, &[]);
        assert!(!adv.over_cap && adv.tips.len() == 4, "{adv:?}");
        let under = AdvertCaps {
            max_bytes: out.len() as u64 - 1,
            ..AdvertCaps::default()
        };
        assert!(parse_small(out.as_bytes(), &under, &[]).over_cap);
        let under = AdvertCaps {
            max_refs: 3,
            ..AdvertCaps::default()
        };
        assert!(parse_small(out.as_bytes(), &under, &[]).over_cap);
    }

    /// R49 review L4: a SHA-256 oid (64 hex digits) with a name of exactly
    /// `max_name` (its peeled line's name included) fits the line buffer,
    /// read through every buffer size.
    #[test]
    fn a_sha256_oid_with_a_name_at_max_name_streams() {
        let caps = AdvertCaps {
            max_name: 60,
            ..AdvertCaps::default()
        };
        let o64 = |c: char| -> String { std::iter::repeat_n(c, 64).collect() };
        let tag = format!("refs/tags/{}", "t".repeat(60 - 10 - 3));
        assert_eq!(tag.len() + 3, 60);
        let head = format!("refs/heads/{}", "h".repeat(60 - 11));
        assert_eq!(head.len(), 60);
        let out = format!(
            "{a}\t{head}\n{b}\t{tag}\n{c}\t{tag}^{{}}\n",
            a = o64('a'),
            b = o64('b'),
            c = o64('c')
        );
        let adv = parse_small(out.as_bytes(), &caps, &[]);
        assert_eq!(adv.unnameable, 0, "{adv:?}");
        assert_eq!(names(&adv), [head.as_str(), tag.as_str()]);
        assert_eq!(adv.tips[1].peeled.as_ref().unwrap().as_str(), o64('c'));
    }

    /// A line longer than `max_name + 128` is drained without being held
    /// and counted as unnameable; its bytes still count.
    #[test]
    fn an_overlong_line_is_drained_and_counted() {
        let caps = AdvertCaps {
            max_bytes: 1 << 20,
            max_refs: 10,
            max_name: 40,
        };
        let mut out = format!("{}\trefs/heads/{}\n", o('a'), "x".repeat(5000));
        out += &format!("{}\trefs/heads/ok\n", o('b'));
        out += &format!("{}\trefs/heads/{}", o('c'), "y".repeat(5000));
        let adv = parse_small(out.as_bytes(), &caps, &[]);
        assert_eq!(names(&adv), ["refs/heads/ok"]);
        assert_eq!(adv.unnameable, 2);
        let tight = AdvertCaps {
            max_bytes: 4000,
            ..caps
        };
        let adv = parse_small(out.as_bytes(), &tight, &["refs/heads/ok"]);
        assert!(adv.over_cap);
        assert_eq!(names(&adv), ["refs/heads/ok"]);
    }

    /// R117 review L4: a tag's peeled `^{}` line is judged against
    /// `max_name` by the tag's name, so every tag kept (name up to
    /// `max_name`) keeps its peeled commit, and one over it is counted once
    /// with its peeled line dropped. Read through every buffer size.
    #[test]
    fn a_tag_near_max_name_keeps_its_peeled_line() {
        let caps = AdvertCaps {
            max_name: 60,
            ..AdvertCaps::default()
        };
        for len in 57..=61 {
            let tag = format!("refs/tags/{}", "t".repeat(len - 10));
            assert_eq!(tag.len(), len);
            let out = format!(
                "{a}\trefs/heads/main\n{b}\t{tag}\n{c}\t{tag}^{{}}\n",
                a = o('a'),
                b = o('b'),
                c = o('c')
            );
            let adv = parse_small(out.as_bytes(), &caps, &[]);
            if len > 60 {
                assert_eq!(names(&adv), ["refs/heads/main"], "{len}");
                assert_eq!(adv.unnameable, 1, "{len}: {adv:?}");
                continue;
            }
            assert_eq!(adv.unnameable, 0, "{len}: {adv:?}");
            assert_eq!(names(&adv), ["refs/heads/main", tag.as_str()], "{len}");
            assert_eq!(
                adv.tips[1].peeled.as_ref().map(Oid::as_str),
                Some(o('c').as_str()),
                "{len}: the tag lost its peeled commit"
            );
        }
    }

    /// R117: the count is of branches and tags, never of lines: a tag's
    /// peeled `^{}` line and refs outside `refs/heads/` and `refs/tags/`
    /// add nothing, whether the name is not UTF-8, over `max_name` or
    /// longer than the line buffer (drained in chunks; `parse_small` also
    /// reads it one byte at a time).
    #[test]
    fn unnameable_counts_refs_not_lines() {
        let caps = AdvertCaps {
            max_bytes: 1 << 20,
            max_refs: 100,
            max_name: 40,
        };
        let mut out = Vec::new();
        let mut line = |name: &[u8]| {
            out.extend_from_slice(format!("{}\t", o('a')).as_bytes());
            out.extend_from_slice(name);
            out.push(b'\n');
        };
        // Not UTF-8: a tag and its peeled line (1), a pull ref (0).
        line(b"refs/tags/t\xff");
        line(b"refs/tags/t\xff^{}");
        line(b"refs/pull/\xff/head");
        // Over `max_name`, under the line buffer: a tag and its peeled
        // line (1), a change ref (0).
        let mid = format!("refs/tags/{}", "m".repeat(60));
        line(mid.as_bytes());
        line(format!("{mid}^{{}}").as_bytes());
        line(format!("refs/changes/{}", "c".repeat(60)).as_bytes());
        // Longer than the line buffer: a branch (1), a tag and its peeled
        // line (1), a pull ref (0).
        line(format!("refs/heads/{}", "h".repeat(5000)).as_bytes());
        let long = format!("refs/tags/{}", "l".repeat(5000));
        line(long.as_bytes());
        line(format!("{long}^{{}}").as_bytes());
        line(format!("refs/pull/{}", "p".repeat(5000)).as_bytes());
        line(b"refs/heads/ok");
        let adv = parse_small(&out, &caps, &[]);
        assert_eq!(names(&adv), ["refs/heads/ok"]);
        assert_eq!(adv.unnameable, 4, "{adv:?}");
        // The last line of the stream, with no newline, counts the same.
        let mut last = format!("{}\trefs/heads/ok\n", o('a')).into_bytes();
        last.extend_from_slice(format!("{}\t{long}^{{}}", o('b')).as_bytes());
        assert_eq!(parse_small(&last, &caps, &[]).unnameable, 0);
        let mut last = format!("{}\trefs/heads/ok\n", o('a')).into_bytes();
        last.extend_from_slice(format!("{}\t{long}", o('b')).as_bytes());
        assert_eq!(parse_small(&last, &caps, &[]).unnameable, 1);
    }

    #[test]
    fn parses_oids_peeled_symref_and_filters() {
        let out = format!(
            "ref: refs/heads/main\tHEAD\n{a}\tHEAD\n{a}\trefs/heads/main\n{b}\trefs/tags/v1\n{c}\trefs/tags/v1^{{}}\n{d}\trefs/tags/light\n{e}\trefs/pull/1/head\n{e}\trefs/changes/01/1/1\n",
            a = o('a'),
            b = o('b'),
            c = o('c'),
            d = o('d'),
            e = o('e'),
        );
        let adv = parse_ls_remote(out.as_bytes(), &AdvertCaps::default(), &none()).unwrap();
        assert_eq!(adv.head.as_deref(), Some("refs/heads/main"));
        let names: Vec<_> = adv.tips.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["refs/heads/main", "refs/tags/light", "refs/tags/v1"]
        );
        let v1 = &adv.tips[2];
        assert_eq!(v1.oid.as_str(), o('b'));
        assert_eq!(v1.peeled.as_ref().unwrap().as_str(), o('c'));
        assert!(adv.tips[1].peeled.is_none());
    }

    #[test]
    fn hostile_input() {
        let caps = AdvertCaps {
            max_bytes: 1 << 20,
            max_refs: 3,
            max_name: 40,
        };
        // Non-UTF-8 and over-long names are counted; invalid names recorded.
        let mut out = Vec::new();
        out.extend_from_slice(format!("{}\trefs/heads/ok\n", o('a')).as_bytes());
        out.extend_from_slice(format!("{}\trefs/heads/", o('a')).as_bytes());
        out.extend_from_slice(b"\xff\xff\n");
        out.extend_from_slice(format!("{}\trefs/heads/{}\n", o('a'), "x".repeat(60)).as_bytes());
        out.extend_from_slice(format!("{}\trefs/heads/a..b\n", o('a')).as_bytes());
        let adv = parse_ls_remote(&out, &caps, &none()).unwrap();
        assert_eq!(adv.tips.len(), 1);
        assert_eq!(adv.unnameable, 2);
        assert_eq!(
            adv.invalid,
            vec![("refs/heads/a..b".to_string(), DropReason::InvalidName)]
        );
        // R19: a control byte makes a name unnameable (counted, never kept
        // as `invalid` or in an error), peeled lines included.
        let mut out = Vec::new();
        for n in [
            "refs/heads/e\u{1b}[2J",
            "refs/tags/t\r",
            "refs/tags/t\r^{}",
            "refs/tags/t\r^{}",
        ] {
            out.extend_from_slice(format!("{}\t{n}\n", o('a')).as_bytes());
        }
        out.extend_from_slice(format!("{}\trefs/heads/d\u{7f}\n", o('a')).as_bytes());
        let caps = AdvertCaps {
            max_refs: 10,
            ..caps
        };
        let adv = parse_ls_remote(&out, &caps, &none()).unwrap();
        assert_eq!(adv.unnameable, 3, "{adv:?}");
        assert!(adv.tips.is_empty() && adv.invalid.is_empty(), "{adv:?}");
        // A repeated valid name is an error that does not name it.
        let dup = format!(
            "{a}\trefs/heads/hidden\n{a}\trefs/heads/hidden\n",
            a = o('a')
        );
        let e = parse_ls_remote(dup.as_bytes(), &caps, &none()).unwrap_err();
        assert!(!e.to_string().contains("hidden"), "{e}");
        let caps = AdvertCaps {
            max_refs: 3,
            ..caps
        };
        // Too many refs is no error (R49): over the cap, unknown refs drop.
        let many: String = (0..4)
            .map(|i| format!("{}\trefs/heads/b{i}\n", o('a')))
            .collect();
        let adv = parse_ls_remote(many.as_bytes(), &caps, &none()).unwrap();
        assert!(adv.over_cap && adv.tips.is_empty(), "{adv:?}");
        // A bad oid, a missing tab and a duplicate are errors.
        assert!(parse_ls_remote(b"zz\trefs/heads/a\n", &caps, &none()).is_err());
        assert!(parse_ls_remote(b"no tab here\n", &caps, &none()).is_err());
        let dup = format!("{a}\trefs/heads/a\n{a}\trefs/heads/a\n", a = o('a'));
        assert!(parse_ls_remote(dup.as_bytes(), &caps, &none()).is_err());
        // A symref to outside refs/heads is ignored.
        let s = format!("ref: refs/meta/config\tHEAD\n{}\trefs/heads/a\n", o('a'));
        assert_eq!(
            parse_ls_remote(s.as_bytes(), &caps, &none()).unwrap().head,
            None
        );
    }

    #[test]
    fn random_bytes_never_panic() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(7);
        let alphabet = b"0123456789abcdef\t\n^{}refs/headstag: HEAD\xff";
        for _ in 0..2000 {
            let n = rng.random_range(0..200);
            let v: Vec<u8> = (0..n)
                .map(|_| alphabet[rng.random_range(0..alphabet.len())])
                .collect();
            let _ = parse_ls_remote(&v, &AdvertCaps::default(), &none());
        }
    }

    /// A remote that accepts and never answers cannot hold a reconcile:
    /// the advertisement is killed (with its process group) at the
    /// deadline and reported as transient.
    #[test]
    fn stalled_remote_times_out() {
        let d = tempfile::tempdir().unwrap();
        let srv = crate::testgit::StalledServer::start();
        let mut opts = GitOptions::new(d.path());
        opts.advertise_timeout = Duration::from_secs(1);
        opts.allow_git_protocol = true; // the stalled fixture speaks git://
        let a = GitAdvertiser {
            opts,
            caps: AdvertCaps::default(),
        };
        let remote = GitRemote {
            url: srv.url(),
            transport: crate::caps::Transport::Git,
        };
        let t = Instant::now();
        let e = a
            .advertise(&remote, &GitCred::none(), &std::sync::Arc::new(none()))
            .unwrap_err();
        let took = t.elapsed();
        assert!(
            matches!(&e, HostError::Transient { detail } if detail.contains("timed out")),
            "{e}"
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        // The trace file was cleaned up.
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// R19 review LOW 1: every "twice" error is fixed text, whichever
    /// path raises it. A peeled line repeated for a tag (new or known)
    /// reaches `parse_line`; the other two paths are checks routing makes
    /// unreachable from the stream, so they are driven directly.
    #[test]
    fn twice_errors_never_name_the_ref() {
        let peeled_twice = HostError::Protocol {
            detail: "a ref was peeled twice".into(),
        };
        let advertised_twice = HostError::Protocol {
            detail: "a ref was advertised twice".into(),
        };
        // parse_line, peeled: a tag's `^{}` line twice, in either group.
        let rep = format!(
            "{a}\trefs/tags/hidden-tag\n{b}\trefs/tags/hidden-tag^{{}}\n{b}\trefs/tags/hidden-tag^{{}}\n",
            a = o('a'),
            b = o('b')
        );
        let caps = AdvertCaps::default();
        for known in [vec![], vec!["refs/tags/hidden-tag"]] {
            let known: BTreeSet<String> = known.iter().map(|s| s.to_string()).collect();
            let e = parse_ls_remote(rep.as_bytes(), &caps, &known).unwrap_err();
            assert_eq!(e, peeled_twice, "known: {known:?}");
        }
        let tip = |c| (Oid::new(o(c)).unwrap(), None);
        let held = |tips: &[&str], peeled: &[&str]| Held {
            tips: tips.iter().map(|n| (n.to_string(), tip('a'))).collect(),
            peeled: peeled
                .iter()
                .map(|n| (n.to_string(), Oid::new(o('b')).unwrap()))
                .collect(),
            invalid: BTreeSet::new(),
        };
        // Held::move_to, both maps.
        let (mut from, mut to) = (
            held(&["refs/heads/hidden-head"], &[]),
            held(&["refs/heads/hidden-head"], &[]),
        );
        assert_eq!(
            from.move_to("refs/heads/hidden-head", &mut to),
            Err(advertised_twice.clone())
        );
        let (mut from, mut to) = (
            held(&[], &["refs/heads/hidden-head"]),
            held(&[], &["refs/heads/hidden-head"]),
        );
        assert_eq!(
            from.move_to("refs/heads/hidden-head", &mut to),
            Err(peeled_twice.clone())
        );
        // The end-of-stream merge, both maps.
        let mut kept = held(&["refs/tags/hidden-tag"], &[]);
        assert_eq!(
            kept.absorb(held(&["refs/tags/hidden-tag"], &[])),
            Err(advertised_twice)
        );
        let mut kept = held(&[], &["refs/tags/hidden-tag"]);
        assert_eq!(
            kept.absorb(held(&[], &["refs/tags/hidden-tag"])),
            Err(peeled_twice)
        );
    }

    /// R77: a server whose ls-remote side prints ref names (and its own
    /// free text) on stderr: the error is the fixed, classified detail,
    /// byte-identical whatever names it printed. The fake upload-pack is
    /// run through the real hardened `GitAdvertiser`.
    #[test]
    fn ls_remote_stderr_never_reaches_the_error() {
        let d = tempfile::tempdir().unwrap();
        let r = crate::testgit::Remote::init(&d.path().join("r.git"));
        let run = |name: &str| {
            let script = d.path().join(format!("up-{}.sh", name.len()));
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n\
                     echo 'error: refs/heads/{name} is hidden from you' >&2\n\
                     echo 'fatal: couldn'\\''t find remote ref refs/heads/{name}' >&2\n\
                     echo 'remote: {name} returned error: 429' >&2\n\
                     exit 3\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let mut opts = crate::testgit::opts(&d.path().join("tmp"));
            opts.extra_config.push(format!(
                "remote.{}.uploadpack={}",
                r.url(),
                script.display()
            ));
            let a = GitAdvertiser {
                opts,
                caps: AdvertCaps::default(),
            };
            let remote = GitRemote {
                url: r.url(),
                transport: crate::caps::Transport::Https,
            };
            a.advertise(&remote, &GitCred::none(), &std::sync::Arc::new(none()))
                .unwrap_err()
        };
        let hidden = run("hidden-secret");
        let other = run("x");
        let text = hidden.to_string();
        assert!(
            !text.contains("hidden") && !text.contains("refs/"),
            "leak: {text}"
        );
        // The fake's own line names a missing ref; the server's 429 line
        // does not throttle.
        assert_eq!(
            hidden,
            HostError::Transient {
                detail: "git ls-remote failed (exit 128): a requested ref is not on the remote"
                    .into()
            }
        );
        assert_eq!(text, other.to_string());
    }

    #[test]
    fn http_429_is_throttled() {
        assert!(matches!(
            git_failure(
                "git ls-remote",
                "exit 128",
                "fatal: unable to access 'https://h.example.test/a.git/': The requested URL returned error: 429",
            ),
            HostError::Throttled { .. }
        ));
        assert_eq!(
            git_failure(
                "git ls-remote",
                "exit 128",
                "fatal: The requested URL returned error: 503"
            ),
            HostError::Transient {
                detail: "git ls-remote failed (exit 128): the remote could not be reached or \
                         the connection broke"
                    .into()
            }
        );
        // The server's own lines do not choose the class.
        assert!(matches!(
            git_failure(
                "git ls-remote",
                "exit 128",
                "remote: The requested URL returned error: 429\nfatal: protocol error: bad line length"
            ),
            HostError::Transient { .. }
        ));
    }

    #[test]
    fn trace2_version() {
        let t = br#"{"event":"version"}
{"event":"data","category":"transfer","key":"negotiated-version","value":"2"}
"#;
        assert_eq!(negotiated_version(t), Some(2));
        assert_eq!(negotiated_version(b"garbage"), None);
    }
}
