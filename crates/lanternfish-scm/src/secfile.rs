//! Checked reads of secret files and trust anchors (TM-G6;
//! `docs/design/security-gaps.md` §2 item 7, `docs/design/deploy.md` §5.2).
//!
//! A secret file (a token, a private key) or a trust anchor (a CA bundle, a
//! certificate) is read only through [`read_checked`]:
//!
//! 1. **The path is walked by hand**, one component at a time, from `/`.
//!    Every directory a name is looked up in must be owned by the effective
//!    uid or root, and must either have no group or other write, or have the
//!    sticky bit with the looked-up entry itself owned by the effective uid
//!    or root. This covers the directories of the *configured* path (where
//!    a symlink lives) as well as those of its target: someone who can write
//!    the configured directory cannot repoint one host's secret at another
//!    daemon-owned file. Symlinks are followed (at most 40), so Kubernetes'
//!    `..data` links and systemd's credentials directory work. A path, or a
//!    link's target, that ends in `/` or `/.` names a directory, as it does
//!    to the kernel: a file named `tok/` or `tok/.`, or reached through a
//!    link to `tok/`, is refused, never read as `tok` (R90).
//! 2. **The final entry** must be a regular file owned by the effective uid
//!    or root. A secret has no group or other bits, except group-read when
//!    the operator opted in (`[secrets] allow_group_read`) and the file's
//!    gid is the effective gid (the Kubernetes `fsGroup` case). A trust
//!    anchor has no group or other write (read is allowed).
//! 3. **The file is opened with `O_NOFOLLOW`** on the resolved path and its
//!    `fstat` `(dev, ino, uid, mode)` must equal what the walk checked. The
//!    bytes are read from that descriptor, so a swap between the check and
//!    the read is refused, never read.
//!
//! Every failure is an error (fail closed). Errors name the path and the
//! offending owner or mode, never the content.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};

/// What kind of file is read, and so which mode rule applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileClass {
    /// A secret: owner-only, or group-read when `allow_group_read` and the
    /// file's gid is the effective gid.
    Secret { allow_group_read: bool },
    /// A certificate or CA bundle: readable by anyone, writable by its
    /// owner only.
    TrustAnchor,
}

/// The effective ids the checks compare against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ids {
    pub euid: u32,
    pub egid: u32,
}

impl Ids {
    /// This process's effective uid and gid.
    pub fn current() -> Self {
        // SAFETY: geteuid and getegid take no arguments, cannot fail and
        // touch no memory.
        #[allow(unsafe_code)]
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Self { euid, egid }
    }

    fn trusted_owner(&self, uid: u32) -> bool {
        uid == self.euid || uid == 0
    }
}

/// Most symlinks followed while resolving one path (Linux's `MAXSYMLINKS`).
const MAX_LINKS: usize = 40;
/// Largest secret or trust anchor read **[T]** (CA bundles run to a few
/// hundred KiB).
const MAX_BYTES: u64 = 4 << 20;

static ALLOW_GROUP_READ: AtomicBool = AtomicBool::new(false);

/// Set the process-wide `[secrets] allow_group_read` used by
/// [`crate::cred::SecretRef::resolve`]. The daemon sets it once at
/// startup from its config; the default is `false` (owner-only).
pub fn set_allow_group_read(v: bool) {
    ALLOW_GROUP_READ.store(v, Ordering::SeqCst);
}

/// The process-wide `allow_group_read` (see [`set_allow_group_read`]).
pub fn allow_group_read() -> bool {
    ALLOW_GROUP_READ.load(Ordering::SeqCst)
}

/// Read `path` as `class` with every check of the module doc, against this
/// process's effective ids.
pub fn read_checked(path: &Path, class: FileClass) -> Result<Vec<u8>> {
    read_checked_as(path, class, Ids::current())
}

/// [`read_checked`] against explicit ids (tests use a foreign uid).
pub fn read_checked_as(path: &Path, class: FileClass, ids: Ids) -> Result<Vec<u8>> {
    let (resolved, md) = resolve_trusted(path, ids)?;
    check_final(path, &md, class, ids)?;
    open_verified(path, &resolved, &md, MAX_BYTES)
}

/// Run every check of [`read_checked`] and drop the bytes.
pub fn check(path: &Path, class: FileClass) -> Result<()> {
    read_checked(path, class).map(drop)
}

fn mode(md: &Metadata) -> u32 {
    md.mode() & 0o7777
}

/// The directory rule for looking `entry` up in `dir` (whose metadata is
/// `dmd`).
fn check_dir(dir: &Path, dmd: &Metadata, entry: &Metadata, ids: Ids) -> Result<()> {
    ensure!(
        ids.trusted_owner(dmd.uid()),
        "directory {} is owned by uid {}: every directory on a secret's path must be owned by \
         uid {} or root",
        dir.display(),
        dmd.uid(),
        ids.euid
    );
    let m = mode(dmd);
    if m & 0o022 != 0 {
        ensure!(
            m & 0o1000 != 0 && ids.trusted_owner(entry.uid()),
            "directory {} has mode {m:o}: a directory on a secret's path that others can write \
             must be sticky, with the entry owned by uid {} or root",
            dir.display(),
            ids.euid
        );
    }
    Ok(())
}

/// Resolve `path` component by component (symlinks followed), checking the
/// directory rule at every lookup. Returns the resolved path and the
/// `lstat` of its final entry (never a symlink).
pub(crate) fn resolve_trusted(path: &Path, ids: Ids) -> Result<(PathBuf, Metadata)> {
    ensure!(
        path.is_absolute(),
        "{} must be an absolute path",
        path.display()
    );
    let ctx = || format!("{}", path.display());
    // Components still to resolve, last first.
    let mut todo: Vec<OsString> = Vec::new();
    push_components(&mut todo, path);
    let mut cur = PathBuf::from("/");
    let mut links = 0usize;
    let mut last: Option<Metadata> = None;
    while let Some(c) = todo.pop() {
        if c == MUST_BE_DIR {
            // The name just resolved was written with a trailing `/` or
            // `/.` (in the configured path or in a link's target): like the
            // kernel (ENOTDIR), it must be a directory.
            let md = std::fs::symlink_metadata(&cur).with_context(ctx)?;
            ensure!(
                md.is_dir(),
                "{}: {} is named as a directory (a trailing '/' or '/.') but is not one",
                path.display(),
                cur.display()
            );
            continue;
        }
        if c == ".." {
            cur.pop();
            last = None;
            continue;
        }
        let next = cur.join(&c);
        let dmd = std::fs::symlink_metadata(&cur).with_context(ctx)?;
        ensure!(
            dmd.is_dir(),
            "{}: {} is not a directory",
            path.display(),
            cur.display()
        );
        let emd = std::fs::symlink_metadata(&next).with_context(ctx)?;
        check_dir(&cur, &dmd, &emd, ids).with_context(ctx)?;
        if emd.file_type().is_symlink() {
            links += 1;
            ensure!(
                links <= MAX_LINKS,
                "{}: more than {MAX_LINKS} symlinks",
                path.display()
            );
            let target = std::fs::read_link(&next).with_context(ctx)?;
            if target.is_absolute() {
                cur = PathBuf::from("/");
            }
            push_components(&mut todo, &target);
            last = None;
            continue;
        }
        cur = next;
        last = Some(emd);
    }
    match last {
        Some(md) => Ok((cur, md)),
        // The path ended in `..` (or is `/`): its entry is the directory
        // reached, whose own lookup was checked on the way down. A secret's
        // final rule refuses it (not a regular file); check_entry_dir
        // wants exactly this directory.
        None => {
            let md = std::fs::symlink_metadata(&cur).with_context(ctx)?;
            Ok((cur, md))
        }
    }
}

/// The directory rule for a file the daemon itself writes (its log file,
/// its pid file; R86): `path`'s directory is resolved as a secret's path is
/// (every lookup on the way checked, symlinks followed), and must itself
/// be owned by the effective uid or root and not group- or
/// other-writable, unless it is sticky (like `/tmp`): there only the
/// entry's own owner can rename or remove it. `path` need not exist.
pub fn check_entry_dir(path: &Path, ids: Ids) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "{} must be an absolute path",
        path.display()
    );
    let dir = path
        .parent()
        .with_context(|| format!("{} has no directory", path.display()))?;
    let (resolved, dmd) = resolve_trusted(dir, ids)?;
    ensure!(dmd.is_dir(), "{} is not a directory", dir.display());
    ensure!(
        ids.trusted_owner(dmd.uid()),
        "directory {} is owned by uid {}: it must be owned by uid {} or root",
        resolved.display(),
        dmd.uid(),
        ids.euid
    );
    let m = mode(&dmd);
    ensure!(
        m & 0o022 == 0 || m & 0o1000 != 0,
        "directory {} has mode {m:o}: a directory others can write must be sticky",
        resolved.display()
    );
    Ok(())
}

/// A marker in the walk's queue, never a component name (a name cannot
/// hold `/`): the name resolved just before it must be a directory.
const MUST_BE_DIR: &str = "/";

/// Queue `p`'s components (last first). A path that ends in `/` or `/.`
/// names a directory, as it does to the kernel, but `Path::components`
/// drops both; a [`MUST_BE_DIR`] marker after its last component keeps
/// that (R90). Used for the configured path and every link target.
fn push_components(todo: &mut Vec<OsString>, p: &Path) {
    let b = p.as_os_str().as_encoded_bytes();
    if b.ends_with(b"/") || b.ends_with(b"/.") || b == b"." {
        todo.push(OsString::from(MUST_BE_DIR));
    }
    let parts: Vec<OsString> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            Component::ParentDir => Some(OsString::from("..")),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
        .collect();
    todo.extend(parts.into_iter().rev());
}

/// The final-entry rule (regular file, owner, mode for `class`).
fn check_final(path: &Path, md: &Metadata, class: FileClass, ids: Ids) -> Result<()> {
    let shown = path.display();
    ensure!(md.is_file(), "{shown} is not a regular file");
    ensure!(
        ids.trusted_owner(md.uid()),
        "{shown} is owned by uid {}; it must be owned by uid {} (the daemon) or root",
        md.uid(),
        ids.euid
    );
    let m = mode(md);
    match class {
        FileClass::TrustAnchor => ensure!(
            m & 0o022 == 0,
            "{shown} has mode {m:o}; it must not be group- or other-writable"
        ),
        FileClass::Secret { allow_group_read } => {
            ensure!(
                m & 0o007 == 0,
                "{shown} has mode {m:o}; a secret must have no other bits (0600 or 0400)"
            );
            if m & 0o070 != 0 {
                ensure!(
                    allow_group_read,
                    "{shown} has mode {m:o}; it must be 0600 or stricter (group read needs \
                     [secrets] allow_group_read = true)"
                );
                ensure!(
                    m & 0o070 == 0o040,
                    "{shown} has mode {m:o}; with allow_group_read only group read is allowed \
                     (0640 or 0440)"
                );
                ensure!(
                    md.gid() == ids.egid,
                    "{shown} has group {} but the daemon's effective group is {}; group read is \
                     accepted only for the daemon's own group",
                    md.gid(),
                    ids.egid
                );
            }
        }
    }
    Ok(())
}

/// Open `resolved` without following a symlink, require its `fstat` to be
/// the entry the checks saw, and read at most `cap` bytes from it.
pub(crate) fn open_verified(
    shown: &Path,
    resolved: &Path,
    checked: &Metadata,
    cap: u64,
) -> Result<Vec<u8>> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(resolved)
        .with_context(|| format!("{}", shown.display()))?;
    let md = f
        .metadata()
        .with_context(|| format!("{}", shown.display()))?;
    ensure!(
        md.is_file()
            && md.dev() == checked.dev()
            && md.ino() == checked.ino()
            && md.uid() == checked.uid()
            && md.mode() == checked.mode(),
        "{} changed between the check and the open; refusing it",
        shown.display()
    );
    let mut buf = Vec::new();
    (&mut f)
        .take(cap + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("{}", shown.display()))?;
    ensure!(
        buf.len() as u64 <= cap,
        "{} is larger than {cap} bytes",
        shown.display()
    );
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SECRET: FileClass = FileClass::Secret {
        allow_group_read: false,
    };
    const GROUP: FileClass = FileClass::Secret {
        allow_group_read: true,
    };

    fn me() -> Ids {
        Ids::current()
    }

    fn chmod(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    /// A private directory (0700) with a file at `mode`.
    fn file(mode: u32) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let p = d.path().join("tok");
        std::fs::write(&p, "s3cr3t\n").unwrap();
        chmod(&p, mode);
        (d, p)
    }

    fn err(r: Result<Vec<u8>>) -> String {
        format!("{:#}", r.expect_err("refused"))
    }

    #[test]
    fn owner_only_secret_reads() {
        let (_d, p) = file(0o600);
        assert_eq!(read_checked(&p, SECRET).unwrap(), b"s3cr3t\n");
        chmod(&p, 0o400);
        assert_eq!(read_checked(&p, SECRET).unwrap(), b"s3cr3t\n");
    }

    #[test]
    fn group_or_other_bits_are_refused() {
        for m in [0o640, 0o604, 0o644, 0o660, 0o440] {
            let (_d, p) = file(m);
            assert!(err(read_checked(&p, SECRET)).contains("0600"), "{m:o}");
        }
    }

    /// `allow_group_read`: 0640/0440 with the daemon's own gid only; group
    /// write and any other bit stay refused.
    #[test]
    fn group_read_opt_in_needs_the_effective_gid() {
        let ids = me();
        for m in [0o640, 0o440] {
            let (_d, p) = file(m);
            assert_eq!(read_checked_as(&p, GROUP, ids).unwrap(), b"s3cr3t\n");
            let other = Ids {
                egid: ids.egid.wrapping_add(1),
                ..ids
            };
            assert!(err(read_checked_as(&p, GROUP, other)).contains("effective group"));
        }
        for m in [0o660, 0o644, 0o604] {
            let (_d, p) = file(m);
            assert!(read_checked_as(&p, GROUP, ids).is_err(), "{m:o}");
        }
    }

    /// A file owned by someone other than the daemon (or root) is refused,
    /// whatever its mode.
    #[test]
    fn wrong_owner_is_refused() {
        let (_d, p) = file(0o600);
        let ids = me();
        let stranger = Ids {
            euid: ids.euid.wrapping_add(1),
            ..ids
        };
        // The temp directory is ours, so the walk fails first on it unless
        // the directory check passes; either way the read is refused.
        let e = err(read_checked_as(&p, SECRET, stranger));
        assert!(e.contains("owned by uid"), "{e}");
        // The final-entry rule on its own.
        let md = std::fs::metadata(&p).unwrap();
        let e = format!(
            "{:#}",
            check_final(&p, &md, SECRET, stranger).expect_err("refused")
        );
        assert!(e.contains(&format!("owned by uid {}", ids.euid)), "{e}");
    }

    #[test]
    fn non_regular_files_are_refused() {
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let sub = d.path().join("dir");
        std::fs::create_dir(&sub).unwrap();
        chmod(&sub, 0o700);
        assert!(err(read_checked(&sub, SECRET)).contains("not a regular file"));
        assert!(read_checked(Path::new("relative/tok"), SECRET).is_err());
        assert!(read_checked(&d.path().join("missing"), SECRET).is_err());
    }

    /// A symlink inside trusted directories is followed; the target is
    /// checked as the file.
    #[test]
    fn symlink_into_a_trusted_directory_is_followed() {
        let (d, p) = file(0o600);
        let link = d.path().join("link");
        std::os::unix::fs::symlink("tok", &link).unwrap();
        assert_eq!(read_checked(&link, SECRET).unwrap(), b"s3cr3t\n");
        // Kubernetes-style: name -> ..data/name, ..data -> ..ts dir.
        let ts = d.path().join("..2026_12_02");
        std::fs::create_dir(&ts).unwrap();
        chmod(&ts, 0o755);
        std::fs::rename(&p, ts.join("tok")).unwrap();
        std::os::unix::fs::symlink("..2026_12_02", d.path().join("..data")).unwrap();
        let k = d.path().join("k8s");
        std::os::unix::fs::symlink("..data/tok", &k).unwrap();
        assert_eq!(read_checked(&k, SECRET).unwrap(), b"s3cr3t\n");
    }

    /// A symlink whose target lies in a directory others can write (not
    /// sticky) is refused, and so is a symlink that sits in such a
    /// directory (its configured path is someone else's to repoint).
    #[test]
    fn symlink_through_a_writable_directory_is_refused() {
        let (d, p) = file(0o600);
        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        chmod(&open, 0o777);
        let target = open.join("tok");
        std::fs::copy(&p, &target).unwrap();
        chmod(&target, 0o600);
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(err(read_checked(&link, SECRET)).contains("must be sticky"));
        // The link lives in the writable directory, the target does not.
        let link2 = open.join("link2");
        std::os::unix::fs::symlink(&p, &link2).unwrap();
        assert!(err(read_checked(&link2, SECRET)).contains("must be sticky"));
        // A group-writable directory counts too.
        chmod(&open, 0o770);
        assert!(read_checked(&link, SECRET).is_err());
    }

    /// A sticky, world-writable directory (`/tmp`) is accepted for entries
    /// owned by the daemon or root.
    #[test]
    fn sticky_world_writable_directory_admits_own_entries() {
        let tmp = std::fs::canonicalize("/tmp").unwrap();
        let md = std::fs::metadata(&tmp).unwrap();
        if mode(&md) & 0o1022 != 0o1022 {
            return; // not a sticky world-writable /tmp on this box
        }
        let d = tempfile::Builder::new().tempdir_in(&tmp).unwrap();
        chmod(d.path(), 0o700);
        let p = d.path().join("tok");
        std::fs::write(&p, "x").unwrap();
        chmod(&p, 0o600);
        assert_eq!(read_checked(&p, SECRET).unwrap(), b"x");
        // The same directory entry under a foreign euid is refused.
        let ids = me();
        let stranger = Ids {
            euid: ids.euid.wrapping_add(1),
            ..ids
        };
        assert!(read_checked_as(&p, SECRET, stranger).is_err());
    }

    /// Swap: the file checked is replaced (rename over it) before the open.
    /// The open sees another inode and refuses it.
    #[test]
    fn swap_between_check_and_open_is_refused() {
        let (d, p) = file(0o600);
        let (resolved, md) = resolve_trusted(&p, me()).unwrap();
        check_final(&p, &md, SECRET, me()).unwrap();
        let other = d.path().join("other");
        std::fs::write(&other, "other-secret").unwrap();
        chmod(&other, 0o600);
        std::fs::rename(&other, &p).unwrap();
        let e = format!(
            "{:#}",
            open_verified(&p, &resolved, &md, MAX_BYTES).expect_err("refused")
        );
        assert!(e.contains("changed between the check and the open"), "{e}");
        // A symlink swapped in at the final path is not followed.
        let (resolved, md) = resolve_trusted(&p, me()).unwrap();
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(d.path().join("elsewhere"), &p).unwrap();
        assert!(open_verified(&p, &resolved, &md, MAX_BYTES).is_err());
        // A mode change between check and open is refused as well.
        let (_d2, q) = file(0o600);
        let (resolved, md) = resolve_trusted(&q, me()).unwrap();
        chmod(&q, 0o644);
        assert!(open_verified(&q, &resolved, &md, MAX_BYTES).is_err());
    }

    #[test]
    fn trust_anchor_may_be_read_by_others_but_not_written() {
        for (m, ok) in [
            (0o644, true),
            (0o444, true),
            (0o600, true),
            (0o664, false),
            (0o646, false),
        ] {
            let (_d, p) = file(m);
            assert_eq!(
                read_checked(&p, FileClass::TrustAnchor).is_ok(),
                ok,
                "{m:o}"
            );
        }
    }

    #[test]
    fn symlink_loops_are_refused() {
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let a = d.path().join("a");
        let b = d.path().join("b");
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        assert!(err(read_checked(&a, SECRET)).contains("symlinks"));
    }

    #[test]
    fn oversized_file_is_refused() {
        let (_d, p) = file(0o600);
        std::fs::write(&p, vec![b'x'; 64]).unwrap();
        let (resolved, md) = resolve_trusted(&p, me()).unwrap();
        assert!(open_verified(&p, &resolved, &md, 63).is_err());
        assert_eq!(open_verified(&p, &resolved, &md, 64).unwrap().len(), 64);
    }

    /// R86 re-read LOW: a path that names a directory, by `..` or by a
    /// trailing `/`, is never read, and neither is a regular file named
    /// with a trailing `/` (the kernel refuses `tok/` with ENOTDIR; the
    /// component walk must not quietly read `tok`).
    #[test]
    fn paths_ending_in_dotdot_or_slash_are_refused() {
        let (d, p) = file(0o600);
        std::fs::create_dir(d.path().join("sub")).unwrap();
        chmod(&d.path().join("sub"), 0o700);
        let dir = d.path().display().to_string();
        std::os::unix::fs::symlink("tok/", d.path().join("lnk-slash")).unwrap();
        std::os::unix::fs::symlink("tok/.", d.path().join("lnk-dot")).unwrap();
        std::os::unix::fs::symlink("tok", d.path().join("lnk-plain")).unwrap();
        let mut read = Vec::new();
        for (path, why) in [
            ("/".to_string(), "the root"),
            (format!("{dir}/"), "a directory with a trailing slash"),
            (format!("{dir}/sub/.."), "a path ending in .."),
            (format!("{}/..", p.display()), "a file followed by .."),
            (format!("{}/", p.display()), "a file with a trailing slash"),
            (
                format!("{}//", p.display()),
                "a file with two trailing slashes",
            ),
            // R90 review L1: forms the byte test missed; the kernel refuses
            // each with ENOTDIR.
            (format!("{}/.", p.display()), "a file followed by /."),
            (format!("{}/./", p.display()), "a file followed by /./"),
            (format!("{dir}/lnk-slash"), "a link to tok/"),
            (format!("{dir}/lnk-dot"), "a link to tok/."),
            (
                format!("{dir}/lnk-plain/"),
                "a link to tok, named with a trailing /",
            ),
        ] {
            if let Ok(b) = read_checked(Path::new(&path), SECRET) {
                read.push(format!("{why} ({path}): {} bytes", b.len()));
            }
        }
        assert!(read.is_empty(), "read, not refused: {read:#?}");
        // The file itself still reads, directly and through a plain link;
        // a link to a directory ending in / still leads to a file in it.
        assert_eq!(read_checked(&p, SECRET).unwrap(), b"s3cr3t\n");
        assert_eq!(
            read_checked(&d.path().join("lnk-plain"), SECRET).unwrap(),
            b"s3cr3t\n"
        );
        let inner = d.path().join("sub").join("inner");
        std::fs::write(&inner, "inner\n").unwrap();
        chmod(&inner, 0o600);
        std::os::unix::fs::symlink("sub/", d.path().join("dlnk")).unwrap();
        assert_eq!(
            read_checked(&d.path().join("dlnk").join("inner"), SECRET).unwrap(),
            b"inner\n"
        );
    }
}
