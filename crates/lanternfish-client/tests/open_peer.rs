//! `lfrg open` serves a connection only when its other end is a socket
//! held by a process of the user's own account.

use std::net::SocketAddr;

use lanternfish_client::open::peer::{ESTABLISHED, PeerLookup, SockRec, Verdict, find, self_test};

const UID: u32 = 501;

fn a(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn rec(local: &str, foreign: &str) -> SockRec {
    let local = a(local);
    SockRec {
        pid: 42,
        uid: UID,
        ruid: UID,
        v6: local.is_ipv6(),
        local,
        foreign: a(foreign),
        state: ESTABLISHED,
    }
}

/// Only the exact socket of the user's process is accepted.
#[test]
fn open_peer_match_compares_the_whole_tuple() {
    let ours = a("127.0.0.1:8000");
    let theirs = a("127.0.0.1:50000");
    let exact = rec("127.0.0.1:50000", "127.0.0.1:8000");
    assert_eq!(find(&[exact], UID, ours, theirs), Verdict::One(42));

    let denied: Vec<(&str, Vec<SockRec>)> = vec![
        ("nothing", vec![]),
        (
            "same ports, another local address",
            vec![rec("127.0.0.2:50000", "127.0.0.1:8000")],
        ),
        (
            "same ports, another foreign address",
            vec![rec("127.0.0.1:50000", "127.0.0.3:8000")],
        ),
        (
            "another foreign port",
            vec![rec("127.0.0.1:50000", "127.0.0.1:8001")],
        ),
        (
            "another local port",
            vec![rec("127.0.0.1:50001", "127.0.0.1:8000")],
        ),
        ("another family", vec![SockRec { v6: true, ..exact }]),
        (
            "another uid's process",
            vec![SockRec {
                uid: 502,
                ruid: 502,
                ..exact
            }],
        ),
        (
            "a process whose real uid is another",
            vec![SockRec { ruid: 0, ..exact }],
        ),
        (
            "a process whose effective uid is another",
            vec![SockRec { uid: 0, ..exact }],
        ),
        ("not established", vec![SockRec { state: 5, ..exact }]),
        (
            "two matching sockets",
            vec![exact, SockRec { pid: 43, ..exact }],
        ),
        (
            "two matching sockets, one of another uid",
            vec![
                exact,
                SockRec {
                    pid: 43,
                    uid: 502,
                    ruid: 502,
                    ..exact
                },
            ],
        ),
    ];
    for (why, recs) in denied {
        assert_ne!(
            find(&recs, UID, ours, theirs),
            Verdict::One(42),
            "allowed: {why}"
        );
    }

    let ours6 = a("[::1]:8000");
    let theirs6 = a("[::1]:50000");
    let exact6 = rec("[::1]:50000", "[::1]:8000");
    assert_eq!(find(&[exact6], UID, ours6, theirs6), Verdict::One(42));
    assert_eq!(
        find(
            &[SockRec {
                v6: false,
                ..exact6
            }],
            UID,
            ours6,
            theirs6
        ),
        Verdict::None
    );
}

#[derive(Debug)]
struct Nobody;
impl PeerLookup for Nobody {
    fn lookup(&self, _: SocketAddr, _: SocketAddr) -> Verdict {
        Verdict::None
    }
}

/// The self-test (the refusal to start is in the start tests): a lookup that cannot find this process's own connection fails
/// the self-test.
#[test]
fn open_refuses_to_start_without_a_peer_check() {
    assert!(self_test(&Nobody).is_err());
}

/// The real lookup finds this test's own connection to `host`,
/// established.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn finds_its_own_connection(host: &str) {
    use lanternfish_client::open::peer::{NO_PID, system};
    use std::net::{TcpListener, TcpStream};

    let look = system().expect("this system has a lookup");
    // Linux names the owner's account, not the process.
    let me = if cfg!(target_os = "macos") {
        std::process::id() as i32
    } else {
        NO_PID
    };
    let l = TcpListener::bind(host).unwrap();
    let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (server, from) = l.accept().unwrap();
    assert_eq!(from, client.local_addr().unwrap());
    assert_eq!(
        look.lookup(server.local_addr().unwrap(), from),
        Verdict::One(me),
        "{host}"
    );
    // The listener's own end is not taken for the client's.
    assert_eq!(
        look.lookup(from, server.local_addr().unwrap()),
        Verdict::One(me),
        "{host}: reversed, it is this process's accepted socket"
    );
}

/// IPv4, and the self-test, which looks up an IPv6 connection too where
/// there is IPv6.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn open_peer_check_finds_its_own_connection() {
    finds_its_own_connection("127.0.0.1:0");
    let look = lanternfish_client::open::peer::system().expect("this system has a lookup");
    self_test(look.as_ref()).unwrap();
}

/// IPv6. macOS always has it; a Linux machine may not, and there the test
/// is listed as ignored rather than passing without a check.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "needs IPv6 on the loopback interface; run with --ignored"
)]
fn open_peer_check_finds_its_own_ipv6_connection() {
    finds_its_own_connection("[::1]:0");
}
