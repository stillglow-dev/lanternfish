//! Which program is at the other end of a loopback connection.
//!
//! `lfrg open` serves a connection only when the socket at its other end
//! is held by a process of the user's own account. On macOS the sockets of
//! the user's processes are listed with libproc. Another user's processes
//! cannot be read at all (the kernel refuses with `EPERM`), so their
//! sockets can never match: a connection from another account is refused
//! because nothing is found, not because something is recognised.
//!
//! On Linux the kernel is asked for the one socket with the connection's
//! addresses and names the account that made it (the `linux` module). It
//! does not name the process. `lfrg open` itself still refuses to run
//! there: how it would start a browser is not decided.
//!
//! The scan produces records; [`find`] decides over them, so the rule can
//! be tested on fixtures.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};

/// TCP state `ESTABLISHED` (`TSI_S_ESTABLISHED`).
pub const ESTABLISHED: i32 = 4;

/// The process id of a socket whose owner's uid is known and whose process
/// is not (Linux).
pub const NO_PID: i32 = 0;

/// One TCP socket held by a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SockRec {
    /// The process holding it, or [`NO_PID`].
    pub pid: i32,
    /// The process's effective uid.
    pub uid: u32,
    /// The process's real uid.
    pub ruid: u32,
    /// An IPv6 socket (else IPv4).
    pub v6: bool,
    /// Its own address and port.
    pub local: SocketAddr,
    /// The address and port it is connected to.
    pub foreign: SocketAddr,
    /// Its TCP state.
    pub state: i32,
}

/// What a lookup found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Exactly one socket, held by a process of the user, established.
    One(i32),
    /// No acceptable socket: not found, or found with another owner or
    /// state.
    None,
    /// More than one socket matches: refused.
    Many,
}

/// The decision over `recs` for a connection accepted on `ours` from
/// `theirs`, for the user `uid`. The other end is the socket whose own
/// address is `theirs` and whose foreign address is `ours`, of the same
/// family. It must be the only such socket, held by a process whose
/// effective and real uid are `uid`, in state `ESTABLISHED`.
pub fn find(recs: &[SockRec], uid: u32, ours: SocketAddr, theirs: SocketAddr) -> Verdict {
    let mut hits = recs
        .iter()
        .filter(|r| r.local == theirs && r.foreign == ours && r.v6 == theirs.is_ipv6());
    let Some(r) = hits.next() else {
        return Verdict::None;
    };
    if hits.next().is_some() {
        return Verdict::Many;
    }
    if r.uid == uid && r.ruid == uid && r.state == ESTABLISHED && ours.is_ipv6() == r.v6 {
        Verdict::One(r.pid)
    } else {
        Verdict::None
    }
}

/// A way to find the other end of a loopback connection.
pub trait PeerLookup: Send + Sync + std::fmt::Debug {
    /// The verdict for a connection accepted on `ours` from `theirs`.
    fn lookup(&self, ours: SocketAddr, theirs: SocketAddr) -> Verdict;

    /// Does a verdict name the process? Else it is `One(NO_PID)`.
    fn names_process(&self) -> bool {
        true
    }
}

/// The system's lookup, where there is one (macOS and Linux).
pub fn system() -> Option<Box<dyn PeerLookup>> {
    #[cfg(target_os = "macos")]
    {
        Some(Box::new(macos::Libproc::new()))
    }
    #[cfg(target_os = "linux")]
    {
        Some(Box::new(linux::SockDiag::new()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// What `/proc/net` shows of IPv6 (Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcNet {
    /// `/proc/net/dev`, which every kernel with networking has, is there:
    /// without it a missing file means only that `/proc` is not.
    dev: bool,
    /// Asking for `/proc/net/if_inet6`: there, or the error.
    if_inet6: Result<(), std::io::ErrorKind>,
}

impl ProcNet {
    fn read() -> ProcNet {
        let there = |p: &str| std::fs::metadata(p).map(|_| ()).map_err(|e| e.kind());
        ProcNet {
            dev: there("/proc/net/dev").is_ok(),
            if_inet6: there("/proc/net/if_inet6"),
        }
    }

    /// The kernel has no IPv6, for any program: `if_inet6` is absent. An
    /// answer that does not show that is taken as "it has".
    fn without_ipv6(self) -> bool {
        self.dev && self.if_inet6 == Err(std::io::ErrorKind::NotFound)
    }
}

/// Does the kernel have no IPv6 at all (Linux)?
#[cfg(target_os = "linux")]
fn kernel_without_ipv6() -> bool {
    ProcNet::read().without_ipv6()
}

/// Does this error from binding `::1` say that there is no IPv6 here, so
/// that no other program can hold `[::1]` either? Any doubt is a no.
pub(crate) fn no_ipv6(e: &std::io::Error) -> bool {
    means_no_ipv6(cfg!(target_os = "linux"), e, ProcNet::read)
}

/// The decision of [`no_ipv6`]. `EADDRNOTAVAIL` says it: there is no such
/// address. On Linux a kernel without IPv6 answers `EAFNOSUPPORT`, but so
/// can a sandbox's filter, for this program alone; that error counts only
/// when `net` shows that the kernel has none. Elsewhere it never counts.
fn means_no_ipv6(linux: bool, e: &std::io::Error, net: impl FnOnce() -> ProcNet) -> bool {
    e.kind() == std::io::ErrorKind::AddrNotAvailable
        || (linux && e.raw_os_error() == Some(libc::EAFNOSUPPORT) && net().without_ipv6())
}

/// Make a loopback connection to a throwaway listener, per family, and
/// require `look` to find its client end in this very process (of this
/// user, where the lookup does not name processes). IPv6 is
/// skipped only when the system has no `::1` ([`no_ipv6`]).
pub fn self_test(look: &dyn PeerLookup) -> Result<(), String> {
    let me = if look.names_process() {
        i32::try_from(std::process::id()).map_err(|_| "process id".to_string())?
    } else {
        NO_PID
    };
    for ip in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        let l = match TcpListener::bind(SocketAddr::new(ip, 0)) {
            Ok(l) => l,
            Err(e) if ip.is_ipv6() && no_ipv6(&e) => continue,
            Err(e) => return Err(format!("{ip}: {e}")),
        };
        let addr = l.local_addr().map_err(|e| e.to_string())?;
        let client = TcpStream::connect(addr).map_err(|e| format!("{ip}: {e}"))?;
        let (server, from) = l.accept().map_err(|e| format!("{ip}: {e}"))?;
        let ours = server.local_addr().map_err(|e| e.to_string())?;
        let v = look.lookup(ours, from);
        drop(client);
        if v != Verdict::One(me) {
            return Err(format!("{ip}: {v:?}"));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos {
    //! libproc: `proc_listpids`, `proc_pidinfo` and `proc_pidfdinfo`. The
    //! `socket_fdinfo` layout is not in `libc`; its offsets come from
    //! `<sys/proc_info.h>` (`offsetof` on this system) and are checked by
    //! [`super::self_test`] at every start.

    use super::{PeerLookup, SockRec, Verdict, find};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    const PROC_UID_ONLY: u32 = 4;
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const SOCKINFO_TCP: i32 = 2;
    const INI_IPV4: u8 = 1;
    const INI_IPV6: u8 = 2;
    /// `sizeof(struct socket_fdinfo)`.
    const FDINFO_SIZE: usize = 792;
    const OFF_KIND: usize = 256;
    const OFF_FPORT: usize = 264;
    const OFF_LPORT: usize = 268;
    const OFF_VFLAG: usize = 288;
    const OFF_FADDR: usize = 296;
    const OFF_LADDR: usize = 312;
    const OFF_STATE: usize = 344;
    /// An IPv4 address's place inside `struct in4in6_addr`.
    const IN4_AT: usize = 12;
    /// Grow a list buffer at most this many times.
    const TRIES: usize = 4;

    /// The libproc scan of the user's processes.
    #[derive(Debug)]
    pub struct Libproc {
        uid: u32,
    }

    impl Libproc {
        pub fn new() -> Self {
            // SAFETY: getuid(2) takes no arguments and cannot fail.
            #[allow(unsafe_code)]
            let uid = unsafe { libc::getuid() };
            Libproc { uid }
        }
    }

    impl PeerLookup for Libproc {
        fn lookup(&self, ours: SocketAddr, theirs: SocketAddr) -> Verdict {
            match scan(self.uid, theirs.port()) {
                Some(recs) => find(&recs, self.uid, ours, theirs),
                // A list that could not be read whole: nothing is known.
                None => Verdict::None,
            }
        }
    }

    /// Fill a buffer of `T` through `call(buf, bytes)`, which returns the
    /// bytes written (or <= 0). A buffer filled to the last byte may be
    /// truncated: grow it and ask again; `None` if it stays full.
    fn list<T: Copy + Default>(
        first: usize,
        mut call: impl FnMut(*mut libc::c_void, libc::c_int) -> libc::c_int,
    ) -> Option<Vec<T>> {
        let size = std::mem::size_of::<T>();
        let mut n = first.max(16) + 64;
        for _ in 0..TRIES {
            let mut buf = vec![T::default(); n];
            let bytes = libc::c_int::try_from(n * size).ok()?;
            let got = call(buf.as_mut_ptr().cast(), bytes);
            if got < 0 {
                return None;
            }
            let got = usize::try_from(got).ok()?;
            if got < n * size {
                buf.truncate(got / size);
                return Some(buf);
            }
            n *= 2;
        }
        None
    }

    /// The TCP sockets whose own port is `port`, of every process of
    /// `uid` that can be read; `None` when a list could not be read whole.
    fn scan(uid: u32, port: u16) -> Option<Vec<SockRec>> {
        scan_with(uid, port, owner)
    }

    /// [`scan`], with the process owner read by `owner`.
    fn scan_with(
        uid: u32,
        port: u16,
        owner: impl Fn(libc::c_int) -> Option<(u32, u32)>,
    ) -> Option<Vec<SockRec>> {
        // SAFETY: with a null buffer proc_listpids only returns the size
        // it needs.
        #[allow(unsafe_code)]
        let need = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
        let need = usize::try_from(need).ok()? / std::mem::size_of::<libc::c_int>();
        // SAFETY: `buf` is valid for `bytes` bytes, the size passed.
        #[allow(unsafe_code)]
        let pids: Vec<libc::c_int> = list(need, |buf, bytes| unsafe {
            libc::proc_listpids(PROC_UID_ONLY, uid, buf, bytes)
        })?;
        let mut out = Vec::new();
        for pid in pids.into_iter().filter(|&p| p > 0) {
            let Some((puid, pruid)) = owner(pid) else {
                // Exited, or not readable: it cannot match.
                continue;
            };
            let Some(fds) = fds(pid) else {
                continue;
            };
            for fd in fds
                .iter()
                .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            {
                if let Some(r) = socket(pid, fd.proc_fd, puid, pruid) {
                    if r.local.port() == port {
                        out.push(r);
                    }
                }
            }
        }
        Some(out)
    }

    /// The effective and real uid of `pid`.
    fn owner(pid: libc::c_int) -> Option<(u32, u32)> {
        let size = std::mem::size_of::<libc::proc_bsdinfo>();
        // SAFETY: proc_bsdinfo is plain data, valid when all zero.
        #[allow(unsafe_code)]
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is valid for `size` bytes, the size passed.
        #[allow(unsafe_code)]
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                libc::c_int::try_from(size).ok()?,
            )
        };
        (usize::try_from(got).ok()? == size).then_some((info.pbi_uid, info.pbi_ruid))
    }

    #[derive(Clone, Copy, Default)]
    #[repr(C)]
    struct FdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    /// The open file descriptors of `pid`, read whole, or `None`.
    fn fds(pid: libc::c_int) -> Option<Vec<FdInfo>> {
        // SAFETY: with a null buffer PROC_PIDLISTFDS returns the size it
        // needs.
        #[allow(unsafe_code)]
        let need =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let need = usize::try_from(need).ok()? / std::mem::size_of::<FdInfo>();
        // SAFETY: `buf` is valid for `bytes` bytes, the size passed.
        #[allow(unsafe_code)]
        list(need, |buf, bytes| unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf, bytes)
        })
    }

    fn u16_be(b: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([b[at], b[at + 1]])
    }

    fn addr(b: &[u8], at: usize, v6: bool) -> IpAddr {
        if v6 {
            let mut a = [0u8; 16];
            a.copy_from_slice(&b[at..at + 16]);
            IpAddr::V6(Ipv6Addr::from(a))
        } else {
            let mut a = [0u8; 4];
            a.copy_from_slice(&b[at + IN4_AT..at + IN4_AT + 4]);
            IpAddr::V4(Ipv4Addr::from(a))
        }
    }

    /// The TCP socket at `fd` of `pid`, or `None` for anything else.
    fn socket(pid: libc::c_int, fd: i32, uid: u32, ruid: u32) -> Option<SockRec> {
        let mut b = [0u8; FDINFO_SIZE];
        // SAFETY: `b` is valid for FDINFO_SIZE bytes, the size passed.
        #[allow(unsafe_code)]
        let got = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd,
                PROC_PIDFDSOCKETINFO,
                b.as_mut_ptr().cast(),
                FDINFO_SIZE as libc::c_int,
            )
        };
        if usize::try_from(got).ok()? != FDINFO_SIZE {
            return None;
        }
        let i32_at = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        if i32_at(OFF_KIND) != SOCKINFO_TCP {
            return None;
        }
        let v6 = match b[OFF_VFLAG] {
            INI_IPV4 => false,
            INI_IPV6 => true,
            _ => return None,
        };
        Some(SockRec {
            pid,
            uid,
            ruid,
            v6,
            local: SocketAddr::new(addr(&b, OFF_LADDR, v6), u16_be(&b, OFF_LPORT)),
            foreign: SocketAddr::new(addr(&b, OFF_FADDR, v6), u16_be(&b, OFF_FPORT)),
            state: i32_at(OFF_STATE),
        })
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::{TcpListener, TcpStream};

        /// The scan records each process's real uid as read, so a process
        /// whose real uid is not the user's is never the other end, even
        /// when its effective uid is.
        #[test]
        fn scan_keeps_the_real_uid() {
            // SAFETY: getuid(2) takes no arguments and cannot fail.
            #[allow(unsafe_code)]
            let uid = unsafe { libc::getuid() };
            let me = i32::try_from(std::process::id()).unwrap();
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let _client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (server, from) = l.accept().unwrap();
            let ours = server.local_addr().unwrap();
            let as_read = |ruid: u32| {
                move |pid: libc::c_int| {
                    owner(pid).map(|(e, _)| (e, if pid == me { ruid } else { e }))
                }
            };
            let recs = scan_with(uid, from.port(), as_read(uid)).unwrap();
            assert_eq!(find(&recs, uid, ours, from), Verdict::One(me));
            let other = uid.wrapping_add(1);
            let recs = scan_with(uid, from.port(), as_read(other)).unwrap();
            assert!(
                recs.iter().any(|r| r.pid == me && r.ruid == other),
                "{recs:?}"
            );
            assert_eq!(find(&recs, uid, ours, from), Verdict::None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ProcNet, means_no_ipv6};
    use std::io::{Error, ErrorKind};

    /// Every error, on Linux and elsewhere, with every answer of
    /// `/proc/net`: `EADDRNOTAVAIL` always means "no IPv6 here", and
    /// `EAFNOSUPPORT` only on a Linux whose `/proc/net` is there and has
    /// no `if_inet6`.
    #[test]
    fn no_ipv6_needs_proof() {
        let absent = Err(ErrorKind::NotFound);
        let mut accepted = 0;
        for linux in [true, false] {
            for dev in [true, false] {
                for if_inet6 in [
                    absent,
                    Ok(()),
                    Err(ErrorKind::PermissionDenied),
                    Err(ErrorKind::NotADirectory),
                    Err(ErrorKind::Other),
                ] {
                    let net = ProcNet { dev, if_inet6 };
                    for n in 1..200 {
                        let got = means_no_ipv6(linux, &Error::from_raw_os_error(n), || net);
                        let proof = linux && dev && if_inet6 == absent;
                        let want = n == libc::EADDRNOTAVAIL || (n == libc::EAFNOSUPPORT && proof);
                        assert_eq!(got, want, "linux {linux}, error {n}, {net:?}");
                        accepted += usize::from(got && n == libc::EAFNOSUPPORT);
                    }
                    let e = Error::other("no error number");
                    assert!(!means_no_ipv6(linux, &e, || net), "{net:?}");
                }
            }
        }
        assert_eq!(accepted, 1);
    }

    /// `/proc/net/if_inet6` is read as it is on this system.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_net_is_read() {
        let net = ProcNet::read();
        assert!(net.dev);
        let there = std::fs::exists("/proc/net/if_inet6").unwrap();
        assert_eq!(net.if_inet6.is_ok(), there);
        assert_eq!(super::kernel_without_ipv6(), !there);
    }
}
