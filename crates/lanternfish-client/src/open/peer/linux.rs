//! `NETLINK_SOCK_DIAG`: the kernel is asked for the one TCP socket with
//! an exact address pair, and answers with its owner's uid and its state.
//!
//! The kernel names the account that made the socket, not the process
//! that holds it, so a record's process id is [`NO_PID`] and its real uid
//! is its uid. An IPv4 connection can belong to an IPv6 socket (its
//! addresses are then `::ffff:a.b.c.d`), so it is looked for in both
//! families; the same socket found twice counts once.
//!
//! Everything that is not one whole, expected answer is a refusal: see
//! [`parse`] for a reply and [`decide`] for the answers together. There is
//! no other source (`/proc/net/tcp` is not read): where the kernel does
//! not answer, nothing is known and nothing is served.

use super::{ESTABLISHED, NO_PID, PeerLookup, SockRec, Verdict, find, kernel_without_ipv6};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// `SOCK_DIAG_BY_FAMILY` (`<linux/sock_diag.h>`), the type of the request
/// and of its answer.
const BY_FAMILY: u16 = 20;
/// `TCP_ESTABLISHED` (`<net/tcp_states.h>`).
const TCP_ESTABLISHED: u8 = 1;
/// `sizeof(struct nlmsghdr)`.
const HEADER: usize = 16;
/// `sizeof(struct inet_diag_req_v2)`.
const REQUEST: usize = 56;
/// `sizeof(struct inet_diag_msg)`.
const MESSAGE: usize = 72;
/// `sizeof(struct nlmsgerr)`: the error and the header it answers.
const ERROR: usize = 4 + HEADER;
/// The most bytes taken of a reply; one that is longer is refused.
const MAX_REPLY: usize = 8 << 10;
/// How long one answer may take. There are at most two.
const WAIT: Duration = Duration::from_millis(500);

/// The lookup through sock_diag, for the sockets of one user.
#[derive(Debug)]
pub struct SockDiag {
    uid: u32,
    /// The uid that stands for accounts without one here, if it is known.
    overflow: fn() -> Option<u32>,
}

impl SockDiag {
    pub fn new() -> Self {
        // SAFETY: getuid(2) takes no arguments and cannot fail.
        #[allow(unsafe_code)]
        let uid = unsafe { libc::getuid() };
        SockDiag {
            uid,
            overflow: overflow_uid,
        }
    }
}

impl PeerLookup for SockDiag {
    fn lookup(&self, ours: SocketAddr, theirs: SocketAddr) -> Verdict {
        // That uid does not tell one account from another.
        if (self.overflow)().is_none_or(|o| o == self.uid) {
            return Verdict::None;
        }
        // The other end's own address is `theirs`.
        match answers(theirs, ours) {
            Ok(a) => decide(&a, self.uid, ours, theirs),
            Err(_) => Verdict::None,
        }
    }

    fn names_process(&self) -> bool {
        false
    }
}

/// The uid the kernel reports for accounts that have no uid in this user
/// namespace; `None` when it cannot be read.
fn overflow_uid() -> Option<u32> {
    std::fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// One reply, understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// There is no such socket.
    Absent,
    /// The kernel refused the request with this error number.
    Refused(i32),
    /// The socket.
    Socket(Found),
}

/// What the kernel says of a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Found {
    local: SocketAddr,
    foreign: SocketAddr,
    state: u8,
    uid: u32,
    /// 0 when no process holds it (any more).
    inode: u32,
    cookie: [u8; 8],
}

/// The answers for the socket whose own address is `local`, connected to
/// `foreign`: one per family it can be in.
fn answers(local: SocketAddr, foreign: SocketAddr) -> io::Result<Vec<Answer>> {
    let s = Netlink::open()?;
    answers_from(
        |seq, l, f| s.ask(seq, l, f),
        kernel_without_ipv6,
        local,
        foreign,
    )
}

/// [`answers`], each question put to `ask`; `no_v6` says that the kernel
/// has no IPv6.
fn answers_from(
    mut ask: impl FnMut(u32, SocketAddr, SocketAddr) -> io::Result<Answer>,
    no_v6: impl FnOnce() -> bool,
    local: SocketAddr,
    foreign: SocketAddr,
) -> io::Result<Vec<Answer>> {
    let (l, f) = (plain(local), plain(foreign));
    match (l.ip(), f.ip()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let v4 = ask(1, l, f)?;
            let mapped = |ip: Ipv4Addr, port| SocketAddr::new(ip.to_ipv6_mapped().into(), port);
            let mut v6 = ask(2, mapped(a, l.port()), mapped(b, f.port()))?;
            // A kernel built without IPv6 does not know the question.
            if v6 == Answer::Refused(libc::EINVAL) && no_v6() {
                v6 = Answer::Absent;
            }
            Ok(vec![v4, v6])
        }
        (IpAddr::V6(_), IpAddr::V6(_)) => Ok(vec![ask(1, l, f)?]),
        _ => Err(bad("two families")),
    }
}

/// `a` with an IPv4-mapped IPv6 address written as the IPv4 address it is.
fn plain(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

/// The decision over `answers`: [`find`]'s, over the distinct sockets
/// among them, and nothing at all if the kernel refused a question.
fn decide(answers: &[Answer], uid: u32, ours: SocketAddr, theirs: SocketAddr) -> Verdict {
    let mut found: Vec<Found> = Vec::new();
    for a in answers {
        match a {
            Answer::Absent => {}
            Answer::Refused(_) => return Verdict::None,
            Answer::Socket(f) if found.contains(f) => {}
            Answer::Socket(f) => found.push(*f),
        }
    }
    let recs: Vec<SockRec> = found
        .iter()
        .map(|f| SockRec {
            pid: NO_PID,
            uid: f.uid,
            ruid: f.uid,
            v6: plain(f.local).is_ipv6(),
            local: plain(f.local),
            foreign: plain(f.foreign),
            state: if f.state == TCP_ESTABLISHED && f.inode != 0 {
                ESTABLISHED
            } else {
                0
            },
        })
        .collect();
    find(&recs, uid, plain(ours), plain(theirs))
}

/// The request number `seq` for the socket whose own address is `local`,
/// connected to `foreign` (both of one family): `struct nlmsghdr`, then
/// `struct inet_diag_req_v2`.
fn request(seq: u32, local: SocketAddr, foreign: SocketAddr) -> Vec<u8> {
    let family = if local.is_ipv6() {
        libc::AF_INET6
    } else {
        libc::AF_INET
    };
    let mut b = Vec::with_capacity(HEADER + REQUEST);
    b.extend(((HEADER + REQUEST) as u32).to_ne_bytes());
    b.extend(BY_FAMILY.to_ne_bytes());
    b.extend((libc::NLM_F_REQUEST as u16).to_ne_bytes());
    b.extend(seq.to_ne_bytes());
    b.extend(0u32.to_ne_bytes()); // to the kernel
    b.extend([family as u8, libc::IPPROTO_TCP as u8, 0, 0]);
    b.extend((1u32 << TCP_ESTABLISHED).to_ne_bytes());
    // struct inet_diag_sockid
    b.extend(local.port().to_be_bytes());
    b.extend(foreign.port().to_be_bytes());
    for ip in [local.ip(), foreign.ip()] {
        let mut a = [0u8; 16];
        match ip {
            IpAddr::V4(v) => a[..4].copy_from_slice(&v.octets()),
            IpAddr::V6(v) => a = v.octets(),
        }
        b.extend(a);
    }
    b.extend(0u32.to_ne_bytes()); // any interface
    b.extend([0xff; 8]); // INET_DIAG_NOCOOKIE
    b
}

/// The `N` bytes at `at`, or `None` past the end.
fn take<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    take(b, at).map(u16::from_ne_bytes)
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    take(b, at).map(u32::from_ne_bytes)
}

/// The reply `b` to request number `seq`. `None` for anything but one
/// whole message, of that number, that is a socket or an error.
fn parse(b: &[u8], seq: u32) -> Option<Answer> {
    let len = usize::try_from(u32_at(b, 0)?).ok()?;
    // The message is all there is: shorter is truncated, and longer
    // carries a second one.
    if len < HEADER || len != b.len() {
        return None;
    }
    let (kind, flags) = (u16_at(b, 4)?, u16_at(b, 6)?);
    if u32_at(b, 8)? != seq || flags & libc::NLM_F_MULTI as u16 != 0 {
        return None;
    }
    let body = b.get(HEADER..)?;
    if kind == libc::NLMSG_ERROR as u16 {
        if body.len() < ERROR {
            return None;
        }
        // Negative error numbers; 0 is an acknowledgement, never asked for.
        let errno = i32::from_ne_bytes(take(body, 0)?).checked_neg()?;
        return match errno {
            libc::ENOENT => Some(Answer::Absent),
            1.. => Some(Answer::Refused(errno)),
            _ => None,
        };
    }
    if kind != BY_FAMILY || body.len() < MESSAGE {
        return None;
    }
    // struct inet_diag_msg; the attributes after it are not used.
    let family = libc::c_int::from(*body.first()?);
    let ip = |at: usize| -> Option<IpAddr> {
        match family {
            libc::AF_INET => Some(Ipv4Addr::from(take::<4>(body, at)?).into()),
            libc::AF_INET6 => Some(Ipv6Addr::from(take::<16>(body, at)?).into()),
            _ => None,
        }
    };
    let port = |at: usize| take(body, at).map(u16::from_be_bytes);
    Some(Answer::Socket(Found {
        local: SocketAddr::new(ip(8)?, port(4)?),
        foreign: SocketAddr::new(ip(24)?, port(6)?),
        state: *body.get(1)?,
        cookie: take(body, 44)?,
        uid: u32_at(body, 64)?,
        inode: u32_at(body, 68)?,
    }))
}

fn bad(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// `sizeof(struct sockaddr_nl)`.
const ADDR_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;

/// The kernel's netlink address (port 0), also as the blank to fill in.
fn kernel() -> libc::sockaddr_nl {
    // SAFETY: sockaddr_nl is plain data, valid when all zero.
    #[allow(unsafe_code)]
    let mut a: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    a.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    a
}

/// A sock_diag socket, used for one lookup.
struct Netlink(OwnedFd);

impl Netlink {
    fn open() -> io::Result<Netlink> {
        // SAFETY: socket(2) with constant arguments; the result is checked.
        #[allow(unsafe_code)]
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_SOCK_DIAG,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just made and is owned by nothing else.
        #[allow(unsafe_code)]
        let s = Netlink(unsafe { OwnedFd::from_raw_fd(fd) });
        // SAFETY: timeval is plain data, valid when all zero.
        #[allow(unsafe_code)]
        let mut wait: libc::timeval = unsafe { std::mem::zeroed() };
        wait.tv_usec = WAIT.as_micros() as libc::suseconds_t;
        // SAFETY: `wait` is a valid timeval of the size passed.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&wait as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(s)
    }

    /// Send the request number `seq`.
    fn send(&self, seq: u32, local: SocketAddr, foreign: SocketAddr) -> io::Result<()> {
        let req = request(seq, local, foreign);
        let to = kernel();
        // SAFETY: `req` and `to` are valid for the sizes passed.
        #[allow(unsafe_code)]
        let sent = unsafe {
            libc::sendto(
                self.0.as_raw_fd(),
                req.as_ptr().cast(),
                req.len(),
                libc::MSG_DONTWAIT,
                (&to as *const libc::sockaddr_nl).cast(),
                ADDR_LEN,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        if usize::try_from(sent) != Ok(req.len()) {
            return Err(bad("request cut short"));
        }
        Ok(())
    }

    /// Ask once, and take exactly one answer.
    fn ask(&self, seq: u32, local: SocketAddr, foreign: SocketAddr) -> io::Result<Answer> {
        self.send(seq, local, foreign)?;
        let mut buf = [0u8; MAX_REPLY];
        let n = self.receive(&mut buf, 0)?;
        let answer = parse(&buf[..n], seq).ok_or_else(|| bad("reply not understood"))?;
        // The kernel answers while it takes the request, so a second
        // answer would be here already.
        match self.receive(&mut buf, libc::MSG_DONTWAIT) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(answer),
            Err(e) => Err(e),
            Ok(_) => Err(bad("more than one reply")),
        }
    }

    /// One datagram from the kernel, whole.
    fn receive(&self, buf: &mut [u8], flags: libc::c_int) -> io::Result<usize> {
        let mut from = kernel();
        let mut from_len = ADDR_LEN;
        // SAFETY: `buf`, `from` and `from_len` are valid for writes of the
        // sizes passed. With MSG_TRUNC the result is the datagram's full
        // length, which may exceed `buf`: it is checked below.
        #[allow(unsafe_code)]
        let got = unsafe {
            libc::recvfrom(
                self.0.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                flags | libc::MSG_TRUNC,
                (&mut from as *mut libc::sockaddr_nl).cast(),
                &mut from_len,
            )
        };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        whole(got as usize, buf.len(), &from, from_len)
    }
}

/// The length of a datagram of `got` bytes received into `room` bytes,
/// if it is whole and the kernel sent it.
fn whole(
    got: usize,
    room: usize,
    from: &libc::sockaddr_nl,
    from_len: libc::socklen_t,
) -> io::Result<usize> {
    if from_len != ADDR_LEN
        || libc::c_int::from(from.nl_family) != libc::AF_NETLINK
        || from.nl_pid != 0
    {
        return Err(bad("not from the kernel"));
    }
    if got > room {
        return Err(bad("reply too long"));
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    const UID: u32 = 1000;
    const SEQ: u32 = 7;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn found(local: &str, foreign: &str) -> Found {
        Found {
            local: a(local),
            foreign: a(foreign),
            state: TCP_ESTABLISHED,
            uid: UID,
            inode: 99,
            cookie: [1, 0, 0, 0, 0, 0, 0, 0],
        }
    }

    /// A kernel message of type `kind`, its length right.
    fn message(kind: u16, seq: u32, body: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(((HEADER + body.len()) as u32).to_ne_bytes());
        b.extend(kind.to_ne_bytes());
        b.extend(0u16.to_ne_bytes());
        b.extend(seq.to_ne_bytes());
        b.extend(4321u32.to_ne_bytes());
        b.extend(body);
        b
    }

    /// The reply that describes `f`, with an attribute after it as the
    /// kernel sends.
    fn reply(f: &Found, seq: u32) -> Vec<u8> {
        // The request lays its address pair out as the answer does.
        let req = request(seq, f.local, f.foreign);
        let mut body = vec![req[HEADER], f.state, 0, 0];
        body.extend(&req[HEADER + 8..HEADER + 8 + 40]);
        body.extend(f.cookie);
        body.extend([0u8; 12]); // expires, rqueue, wqueue
        body.extend(f.uid.to_ne_bytes());
        body.extend(f.inode.to_ne_bytes());
        assert_eq!(body.len(), MESSAGE);
        body.extend([5, 0, 8, 0, 0, 0, 0, 0]);
        message(BY_FAMILY, seq, &body)
    }

    fn error(errno: i32, seq: u32) -> Vec<u8> {
        let mut body = (-errno).to_ne_bytes().to_vec();
        body.extend([0u8; HEADER]);
        message(libc::NLMSG_ERROR as u16, seq, &body)
    }

    #[test]
    fn whole_replies_are_read() {
        for f in [
            found("127.0.0.1:50000", "127.0.0.1:8000"),
            found("[::1]:50000", "[::1]:8000"),
            found("[::ffff:127.0.0.1]:50000", "[::ffff:127.0.0.1]:8000"),
        ] {
            assert_eq!(parse(&reply(&f, SEQ), SEQ), Some(Answer::Socket(f)));
        }
        assert_eq!(parse(&error(libc::ENOENT, SEQ), SEQ), Some(Answer::Absent));
        assert_eq!(
            parse(&error(libc::EPERM, SEQ), SEQ),
            Some(Answer::Refused(libc::EPERM))
        );
    }

    /// Every reply that is not one whole expected message is refused.
    #[test]
    fn malformed_replies_are_refused() {
        let good = reply(&found("127.0.0.1:50000", "127.0.0.1:8000"), SEQ);
        // Cut anywhere, with the length it claims or with one that fits.
        for whole in [&good, &error(libc::ENOENT, SEQ)] {
            for n in 0..whole.len() {
                assert_eq!(parse(&whole[..n], SEQ), None, "cut to {n}");
            }
        }
        for n in 0..HEADER + MESSAGE {
            let mut b = good[..n].to_vec();
            if n >= 4 {
                b[..4].copy_from_slice(&(n as u32).to_ne_bytes());
            }
            assert_eq!(parse(&b, SEQ), None, "a message of {n}");
        }
        for n in HEADER..HEADER + ERROR {
            let mut b = error(libc::ENOENT, SEQ)[..n].to_vec();
            b[..4].copy_from_slice(&(n as u32).to_ne_bytes());
            assert_eq!(parse(&b, SEQ), None, "an error of {n}");
        }
        let with = |at: usize, v: &[u8]| {
            let mut b = good.clone();
            b[at..at + v.len()].copy_from_slice(v);
            b
        };
        let twice = [good.clone(), good.clone()].concat();
        let mut twice_as_one = twice.clone();
        twice_as_one[..4].copy_from_slice(&(good.len() as u32).to_ne_bytes());
        for (why, b) in [
            ("two messages", twice),
            ("two messages, the first's length", twice_as_one),
            ("a length of 0", with(0, &0u32.to_ne_bytes())),
            ("a length under the header", with(0, &15u32.to_ne_bytes())),
            ("the largest length", with(0, &u32::MAX.to_ne_bytes())),
            ("another type", with(4, &21u16.to_ne_bytes())),
            (
                "the end of a list",
                with(4, &(libc::NLMSG_DONE as u16).to_ne_bytes()),
            ),
            (
                "part of a list",
                with(6, &(libc::NLM_F_MULTI as u16).to_ne_bytes()),
            ),
            ("another sequence number", with(8, &8u32.to_ne_bytes())),
            ("another family", with(HEADER, &[1])),
            ("an error of another request", error(libc::ENOENT, SEQ + 1)),
            ("an acknowledgement", error(0, SEQ)),
            ("a positive error", error(-libc::ENOENT, SEQ)),
            ("an error without a negative", error(i32::MIN + 1, SEQ)),
        ] {
            assert_eq!(parse(&b, SEQ), None, "{why}");
        }
    }

    /// A datagram longer than the buffer, or from another program.
    #[test]
    fn cut_or_foreign_datagrams_are_refused() {
        let k = kernel();
        assert_eq!(whole(100, 100, &k, ADDR_LEN).unwrap(), 100);
        assert!(whole(101, 100, &k, ADDR_LEN).is_err());
        assert!(whole(100, 100, &k, ADDR_LEN - 1).is_err());
        assert!(whole(100, 100, &k, 0).is_err());
        let mut other = kernel();
        other.nl_pid = 4321;
        assert!(whole(100, 100, &other, ADDR_LEN).is_err());
        let mut other = kernel();
        other.nl_family = libc::AF_INET as libc::sa_family_t;
        assert!(whole(100, 100, &other, ADDR_LEN).is_err());
    }

    #[test]
    fn only_one_established_socket_of_the_user_is_accepted() {
        let (ours, theirs) = (a("127.0.0.1:8000"), a("127.0.0.1:50000"));
        let v4 = found("127.0.0.1:50000", "127.0.0.1:8000");
        let mapped = found("[::ffff:127.0.0.1]:50000", "[::ffff:127.0.0.1]:8000");
        let (s, none) = (Answer::Socket, Answer::Absent);
        let one = Verdict::One(NO_PID);
        for (why, answers) in [
            ("IPv4 only", [s(v4), none]),
            ("the same socket in both", [s(v4), s(v4)]),
            ("a dual-stack client", [none, s(mapped)]),
            ("a dual-stack client in both", [s(mapped), s(mapped)]),
        ] {
            assert_eq!(decide(&answers, UID, ours, theirs), one, "{why}");
        }
        let mapped_ours = a("[::ffff:127.0.0.1]:8000");
        let mapped_theirs = a("[::ffff:127.0.0.1]:50000");
        assert_eq!(
            decide(&[s(v4), none], UID, mapped_ours, mapped_theirs),
            one,
            "a dual-stack listener"
        );
        let refused = Answer::Refused(libc::EPERM);
        for (why, answers) in [
            ("nothing", [none, none]),
            ("a refused question", [s(v4), refused]),
            ("the other question refused", [refused, s(v4)]),
            ("two sockets", [s(v4), s(mapped)]),
            (
                "two cookies",
                [
                    s(v4),
                    s(Found {
                        cookie: [2; 8],
                        ..v4
                    }),
                ],
            ),
            ("another uid", [s(Found { uid: 0, ..v4 }), none]),
            ("held by nobody", [s(Found { inode: 0, ..v4 }), none]),
            (
                "the listener's own end",
                [s(found("127.0.0.1:8000", "127.0.0.1:50000")), none],
            ),
            (
                "a listener on the port",
                [s(found("127.0.0.1:50000", "0.0.0.0:0")), none],
            ),
            (
                "another address",
                [s(found("127.0.0.2:50000", "127.0.0.1:8000")), none],
            ),
        ] {
            assert_ne!(decide(&answers, UID, ours, theirs), one, "{why}");
        }
        for state in (0..=u8::MAX).filter(|&x| x != TCP_ESTABLISHED) {
            assert_eq!(
                decide(&[s(Found { state, ..v4 })], UID, ours, theirs),
                Verdict::None,
                "state {state}"
            );
        }
        let v6 = found("[::1]:50000", "[::1]:8000");
        let (ours6, theirs6) = (a("[::1]:8000"), a("[::1]:50000"));
        assert_eq!(decide(&[s(v6)], UID, ours6, theirs6), one);
        assert_eq!(decide(&[s(v6)], UID, ours, theirs), Verdict::None);
        assert_eq!(decide(&[s(v4)], UID, ours6, theirs6), Verdict::None);
    }

    /// A connection to a throwaway listener: client, accepted end, and the
    /// two addresses as `lookup` takes them.
    fn connect(to: IpAddr) -> (TcpStream, TcpStream, SocketAddr, SocketAddr) {
        let l = TcpListener::bind(SocketAddr::new(to, 0)).unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (server, theirs) = l.accept().unwrap();
        let ours = server.local_addr().unwrap();
        (client, server, ours, theirs)
    }

    /// Accept within ten seconds.
    fn accept(l: &TcpListener) -> (TcpStream, SocketAddr) {
        l.set_nonblocking(true).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match l.accept() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < until, "no client came");
                    std::thread::sleep(Duration::from_millis(10));
                }
                got => return got.unwrap(),
            }
        }
    }

    fn inode(s: &TcpStream) -> u32 {
        let f = std::fs::File::from(OwnedFd::from(s.try_clone().unwrap()));
        f.metadata().unwrap().ino() as u32
    }

    /// The socket found is the client's very socket, not the listener's
    /// end of the connection.
    #[test]
    fn the_client_end_is_the_one_found() {
        let (client, server, ours, theirs) = connect(Ipv4Addr::LOCALHOST.into());
        let got = answers(theirs, ours).unwrap();
        let socks: Vec<Found> = got
            .iter()
            .filter_map(|a| match a {
                Answer::Socket(f) => Some(*f),
                _ => None,
            })
            .collect();
        assert!(!socks.is_empty(), "{got:?}");
        assert!(socks.iter().all(|f| f.inode == inode(&client)), "{got:?}");
        assert_ne!(inode(&client), inode(&server));
        let look = SockDiag::new();
        assert_eq!(look.lookup(ours, theirs), Verdict::One(NO_PID));
        // Closed by the client, though the listener's end is still open.
        drop(client);
        assert_eq!(look.lookup(ours, theirs), Verdict::None);
        drop(server);
    }

    /// The same connection, looked up for another user.
    #[test]
    fn another_uid_is_refused() {
        let (_client, _server, ours, theirs) = connect(Ipv4Addr::LOCALHOST.into());
        let me = SockDiag::new();
        let other = SockDiag {
            uid: me.uid ^ 1,
            ..me
        };
        assert_eq!(other.lookup(ours, theirs), Verdict::None);
    }

    #[test]
    fn the_uid_that_stands_for_unknown_accounts_is_refused() {
        let text = std::fs::read_to_string("/proc/sys/kernel/overflowuid").unwrap();
        assert_eq!(overflow_uid(), Some(text.trim().parse().unwrap()));
        // This user's own connection, with this uid as that one.
        let (_client, _server, ours, theirs) = connect(Ipv4Addr::LOCALHOST.into());
        let uid = SockDiag::new().uid;
        let with = |overflow| SockDiag { uid, overflow }.lookup(ours, theirs);
        assert_eq!(with(|| Some(u32::MAX)), Verdict::One(NO_PID));
        assert_eq!(with(|| Some(SockDiag::new().uid)), Verdict::None);
        assert_eq!(with(|| None), Verdict::None, "it cannot be read");
    }

    /// An IPv4 connection is asked for in both families, and the second
    /// answer counts. A refusal of the IPv6 question passes for "no such
    /// socket" only as the answer of a kernel that has no IPv6.
    #[test]
    fn an_ipv4_connection_is_asked_for_in_both_families() {
        let (ours, theirs) = (a("127.0.0.1:8000"), a("127.0.0.1:50000"));
        let v4 = (1, theirs, ours);
        let v6 = (
            2,
            a("[::ffff:127.0.0.1]:50000"),
            a("[::ffff:127.0.0.1]:8000"),
        );
        let sock = Answer::Socket(found("127.0.0.1:50000", "127.0.0.1:8000"));
        let refused = Answer::Refused;
        for (second, no_v6, expected) in [
            (Answer::Absent, false, Answer::Absent),
            (sock, false, sock),
            (refused(libc::EINVAL), true, Answer::Absent),
            (refused(libc::EINVAL), false, refused(libc::EINVAL)),
            (refused(libc::EPERM), true, refused(libc::EPERM)),
        ] {
            let mut asked = Vec::new();
            let got = answers_from(
                |seq, l, f| {
                    asked.push((seq, l, f));
                    Ok(if seq == 1 { sock } else { second })
                },
                || no_v6,
                theirs,
                ours,
            );
            assert_eq!(asked, [v4, v6]);
            assert_eq!(got.unwrap(), [sock, expected], "{second:?}, {no_v6}");
        }
        // An IPv6 question that fails leaves no answer at all.
        let fails = |seq, _, _| if seq == 1 { Ok(sock) } else { Err(bad("no")) };
        assert!(answers_from(fails, || true, theirs, ours).is_err());
        // An IPv6 connection is only ever an IPv6 socket's.
        let (l, f) = (a("[::1]:50000"), a("[::1]:8000"));
        let mut asked = Vec::new();
        let ask = |seq, l, f| {
            asked.push((seq, l, f));
            Ok(Answer::Absent)
        };
        answers_from(ask, || false, l, f).unwrap();
        assert_eq!(asked, [(1, l, f)]);
    }

    /// The kernel answers twice, here because it was asked twice: the
    /// first answer is good, and still nothing is taken.
    #[test]
    fn a_second_reply_is_refused() {
        let (_client, _server, ours, theirs) = connect(Ipv4Addr::LOCALHOST.into());
        let s = Netlink::open().unwrap();
        assert!(matches!(s.ask(SEQ, theirs, ours), Ok(Answer::Socket(_))));
        s.send(SEQ, theirs, ours).unwrap();
        let e = s.ask(SEQ, theirs, ours).unwrap_err();
        assert_eq!(e.to_string(), "more than one reply");
    }

    /// The netlink socket is not passed on to a program started meanwhile,
    /// and waits for an answer no longer than [`WAIT`].
    #[test]
    fn the_netlink_socket_is_closed_on_exec_and_does_not_wait_for_ever() {
        let s = Netlink::open().unwrap();
        // SAFETY: F_GETFD takes no argument.
        #[allow(unsafe_code)]
        let flags = unsafe { libc::fcntl(s.0.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags, libc::FD_CLOEXEC);
        // The setting first: without it the read below would never end.
        // SAFETY: timeval is plain data, valid when all zero.
        #[allow(unsafe_code)]
        let mut wait: libc::timeval = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
        // SAFETY: `wait` and `len` are valid for writes of the sizes
        // passed.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::getsockopt(
                s.0.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&mut wait as *mut libc::timeval).cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        // The kernel keeps it in its own ticks, rounded up.
        let set = Duration::new(wait.tv_sec as u64, wait.tv_usec as u32 * 1000);
        assert!(
            set >= WAIT && set < WAIT + Duration::from_millis(50),
            "{set:?}"
        );
        // Nothing was asked, so nothing comes.
        let e = s.receive(&mut [0u8; 64], 0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    }

    /// A real client of another account, on a connection this process
    /// accepted: refused for this user, found for that one, except when
    /// that one's uid stands for unknown accounts.
    #[test]
    #[ignore = "needs root, to start a client as another user; run with --ignored"]
    fn a_client_of_another_account_is_refused() {
        const OTHER: u32 = 54321;
        let me = SockDiag::new();
        assert_eq!(me.uid, 0, "only root can start a client as another user");
        let unknown = overflow_uid().unwrap();
        for uid in [0, OTHER, unknown] {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            // It connects, then waits for the end of the connection.
            let mut child = Command::new("bash")
                .args(["-c", "exec 3<>/dev/tcp/127.0.0.1/$0; read -r -u 3 _"])
                .arg(port.to_string())
                .current_dir("/")
                .stdin(Stdio::null())
                .uid(uid)
                .gid(uid)
                .spawn()
                .unwrap();
            let (server, theirs) = accept(&l);
            let ours = server.local_addr().unwrap();
            let mine = me.lookup(ours, theirs);
            let its = SockDiag { uid, ..me }.lookup(ours, theirs);
            drop(server);
            child.wait().unwrap();
            let found_if = |yes| {
                if yes {
                    Verdict::One(NO_PID)
                } else {
                    Verdict::None
                }
            };
            assert_eq!(mine, found_if(uid == 0), "a client of uid {uid}");
            assert_eq!(its, found_if(uid != unknown), "a client of uid {uid}");
        }
    }

    /// IPv6, and an IPv6 socket that speaks IPv4. Where there is IPv6,
    /// `self_test` looks up an IPv6 connection in every run
    /// (`open_peer_check_finds_its_own_connection`).
    #[test]
    #[ignore = "needs IPv6 on the loopback interface; run with --ignored"]
    fn ipv6_clients_are_found() {
        let look = SockDiag::new();
        let (_c, _s, ours, theirs) = connect(Ipv6Addr::LOCALHOST.into());
        assert_eq!(look.lookup(ours, theirs), Verdict::One(NO_PID));

        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
        let _client = TcpStream::connect((mapped, port)).unwrap();
        let (server, theirs) = l.accept().unwrap();
        assert_eq!(
            look.lookup(server.local_addr().unwrap(), theirs),
            Verdict::One(NO_PID)
        );
    }
}
