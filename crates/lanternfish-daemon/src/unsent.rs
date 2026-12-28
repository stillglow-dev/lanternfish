//! What the kernel holds of replies that their clients do not read.
//!
//! A reply counts against the memory all callers share until it was sent.
//! What the kernel took over counts as sent, although it is memory of this
//! host (and of the service's or container's memory limit) until the client
//! has it. So this memory has a bound of its own, `max_connections` times
//! [`SEND_BUFFER`], and [`WIDE_BYTES`]:
//!
//! - each accepted socket has a send buffer of that fixed size, which the
//!   kernel does not make larger;
//! - a connection keeps its place among `max_connections` until the kernel
//!   holds nothing more of it, closed or not. A close by itself would leave
//!   the data with the kernel for as long as it likes, and free the place
//!   for the next connection. After the idle timeout the rest is dropped and
//!   the client sees a reset. A server that stops takes no more connections,
//!   so it leaves the rest to the kernel and does not wait.
//!
//! A client far away would get a large reply slowly through so small a
//! buffer, which it can have once in each round trip. So a few connections
//! at a time, whose clients have taken the first part of a large reply, get
//! the buffer the kernel finds right, as many as [`WIDE_BYTES`] allows. When
//! all of these are taken, a large reply is slower and nothing else. What
//! counts is what the client's machine took, so a client that reads nothing
//! can have one of them as well, for as long as its connection may live and
//! the idle timeout after that.
//!
//! `TCP_USER_TIMEOUT` would not do: it exists on Linux only, and a closed
//! socket that waits for it counts against no limit.
//!
//! What the kernel holds of requests that the server has not read yet is
//! bounded where it listens ([`crate::listen::bind`]).

use std::io;
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

/// The most the kernel holds of what one connection has to send, its own
/// cost included: some 220 KiB of a reply [T]. Linux allows no more without
/// a change of its `net.core.wmem_max`.
pub const SEND_BUFFER: usize = 416 << 10;

/// The most the kernel holds of all wide connections together [T].
pub const WIDE_BYTES: usize = 128 << 20;

/// How much of a reply the kernel took over before the connection may be
/// wide: the client's machine has more than half of it by then, whether the
/// client itself has read that or not.
const WIDE_AFTER: usize = 2 * SEND_BUFFER;

/// The buffer of a wide connection where the kernel does not choose it.
#[cfg(not(target_os = "linux"))]
const WIDE_BUFFER: usize = 4 << 20;

/// The most one wide connection holds; `None`: there are to be none.
fn wide_buffer() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_wmem").ok()?;
        s.split_whitespace().nth(2)?.parse().ok().filter(|n| *n > 0)
    }
    #[cfg(not(target_os = "linux"))]
    Some(WIDE_BUFFER)
}

/// The places of wide connections, shared by all listeners.
pub(crate) fn wide_places() -> Arc<Semaphore> {
    static PLACES: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PLACES
        .get_or_init(|| Arc::new(Semaphore::new(wide_buffer().map_or(0, |n| WIDE_BYTES / n))))
        .clone()
}

/// How often a closed connection is looked at, at the longest.
const LOOK: Duration = Duration::from_millis(100);

/// Give `s` a send buffer of [`SEND_BUFFER`].
fn bound(s: &TcpStream) -> io::Result<()> {
    // Linux takes twice what it is asked for.
    let ask = if cfg!(target_os = "linux") {
        SEND_BUFFER / 2
    } else {
        SEND_BUFFER
    };
    set(s, libc::SO_SNDBUF, ask)
}

/// Have the kernel choose the size again (Linux 5.14 and later), or make it
/// large.
fn widen(s: &TcpStream) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return set(s, libc::SO_BUF_LOCK, 0);
    #[cfg(not(target_os = "linux"))]
    set(s, libc::SO_SNDBUF, WIDE_BUFFER)
}

#[allow(unsafe_code)]
fn set(s: &TcpStream, option: libc::c_int, to: usize) -> io::Result<()> {
    let ask = libc::c_int::try_from(to).unwrap_or(libc::c_int::MAX);
    // SAFETY: the descriptor is open while `s` lives, and the option is an
    // int, whose size is given.
    let r = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw const ask).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Bytes the kernel holds that `s` has to send or that its peer has not
/// acknowledged. None after a reset. A system that cannot tell counts as
/// none, and so does a read that fails, on macOS also that of the state: the
/// connection is closed as usual, and its place is free.
fn held(s: &TcpStream) -> usize {
    #[cfg(target_os = "linux")]
    {
        let v = option(s, libc::SOL_SOCKET, libc::SO_MEMINFO);
        v.map_or(0, |v| v[libc::SK_MEMINFO_WMEM_QUEUED as usize] as usize)
    }
    #[cfg(target_vendor = "apple")]
    {
        // After a reset, macOS goes on giving the number of before. Only
        // that state counts as none: a connection that either side is
        // closing still has to deliver what it holds.
        if state(s).is_none_or(|state| state == CLOSED) {
            return 0;
        }
        option(s, libc::SOL_SOCKET, libc::SO_NWRITE).map_or(0, |v| v[0] as usize)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = s;
        0
    }
}

/// `TCPS_CLOSED` of macOS.
#[cfg(target_vendor = "apple")]
const CLOSED: u8 = 0;

/// The TCP state, the first byte of what macOS tells of a connection.
#[cfg(target_vendor = "apple")]
fn state(s: &TcpStream) -> Option<u8> {
    let v = option(s, libc::IPPROTO_TCP, libc::TCP_CONNECTION_INFO)?;
    Some(v[0].to_ne_bytes()[0])
}

/// The start of what the kernel answers for `name`; `None`: an error.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[allow(unsafe_code)]
fn option(s: &TcpStream, level: libc::c_int, name: libc::c_int) -> Option<[u32; 16]> {
    let mut v = [0u32; 16];
    let mut len = size_of_val(&v) as libc::socklen_t;
    // SAFETY: the descriptor is open while `s` lives; the kernel writes at
    // most `len` bytes to `v`, which any bytes are valid for.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            level,
            name,
            v.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    (r == 0).then_some(v)
}

/// An accepted connection and its place among `max_connections`, which is
/// free when the kernel holds nothing more of it (module docs).
#[derive(Debug)]
pub(crate) struct Accepted {
    /// Taken when dropped only.
    open: Option<(TcpStream, OwnedSemaphorePermit)>,
    /// How long the client has for the rest after the close.
    rest: Duration,
    /// True once the server stops.
    stops: watch::Receiver<bool>,
    /// What the kernel took since the client last sent something.
    taken: usize,
    wide_places: Arc<Semaphore>,
    /// The place of a wide connection.
    wide: Option<OwnedSemaphorePermit>,
}

impl Accepted {
    pub(crate) fn new(
        s: TcpStream,
        place: OwnedSemaphorePermit,
        rest: Duration,
        stops: watch::Receiver<bool>,
        wide_places: Arc<Semaphore>,
    ) -> io::Result<Self> {
        bound(&s)?;
        Ok(Accepted {
            open: Some((s, place)),
            rest,
            stops,
            taken: 0,
            wide_places,
            wide: None,
        })
    }

    /// The kernel took `bytes` more of a reply.
    fn took(&mut self, bytes: usize) {
        let before = self.taken;
        self.taken = before.saturating_add(bytes);
        if before > WIDE_AFTER || self.taken <= WIDE_AFTER || self.wide.is_some() {
            return;
        }
        // Tried once for each reply.
        if let Some((s, _)) = &self.open
            && let Ok(wide) = self.wide_places.clone().try_acquire_owned()
            && widen(s).is_ok()
        {
            self.wide = Some(wide);
        }
    }

    /// The client sent something: the next request, if the last reply has
    /// left. Then the connection is not wide any more.
    fn asked(&mut self) {
        self.taken = 0;
        if self.wide.is_some()
            && let Some((s, _)) = &self.open
            && held(s) == 0
            && bound(s).is_ok()
        {
            self.wide = None;
        }
    }

    fn tcp(self: Pin<&mut Self>) -> io::Result<Pin<&mut TcpStream>> {
        match &mut self.get_mut().open {
            Some((s, _)) => Ok(Pin::new(s)),
            None => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl Drop for Accepted {
    fn drop(&mut self) {
        let Some((s, place)) = self.open.take() else {
            return;
        };
        if held(&s) == 0 {
            return;
        }
        // Without a runtime the process is ending.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let places = (place, self.wide.take());
            rt.spawn(deliver(s, places, self.rest, self.stops.clone()));
        }
    }
}

/// Close `s` when its client has what the kernel holds, after `rest` at the
/// latest, or when the server stops; then free its places.
async fn deliver(
    mut s: TcpStream,
    places: (OwnedSemaphorePermit, Option<OwnedSemaphorePermit>),
    rest: Duration,
    mut stops: watch::Receiver<bool>,
) {
    // The client sees the end after the data, as with a plain close.
    let _ = s.shutdown().await;
    let until = Instant::now() + rest;
    let mut wait = Duration::from_millis(1);
    while held(&s) > 0 {
        if Instant::now() >= until {
            // The close drops what is left.
            let _ = s.set_zero_linger();
            break;
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => wait = (wait * 2).min(LOOK),
            // An error: the listener is gone.
            _ = stops.wait_for(|stop| *stop) => break,
        }
    }
    drop(s);
    drop(places);
}

impl AsyncRead for Accepted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(self.as_mut().tcp()?.poll_read(cx, buf))?;
        if buf.filled().len() > before {
            self.asked();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Accepted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(self.as_mut().tcp()?.poll_write(cx, buf))?;
        self.took(n);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tcp()?.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tcp()?.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(self.as_mut().tcp()?.poll_write_vectored(cx, bufs))?;
        self.took(n);
        Poll::Ready(Ok(n))
    }

    fn is_write_vectored(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|(s, _)| s.is_write_vectored())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpSocket};

    const LARGE: usize = 32 << 20;

    /// An accepted connection, with `wide` places, its client, and the
    /// listener's end of the stop signal: without it the listener is gone.
    async fn pair(wide: &Arc<Semaphore>) -> (Accepted, TcpStream, watch::Sender<bool>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = TcpSocket::new_v4().unwrap();
        c.set_recv_buffer_size(4096).unwrap();
        let c = c.connect(l.local_addr().unwrap()).await.unwrap();
        let place = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let (s, _) = l.accept().await.unwrap();
        let rest = Duration::from_secs(20);
        let (listener, stops) = watch::channel(false);
        (
            Accepted::new(s, place, rest, stops, wide.clone()).unwrap(),
            c,
            listener,
        )
    }

    /// Write until the kernel takes no more for a while: how much it took.
    async fn fill(s: &mut Accepted) -> usize {
        let (part, mut all) = (vec![0; 64 << 10], 0);
        while all < LARGE {
            match tokio::time::timeout(Duration::from_millis(300), s.write(&part)).await {
                Ok(n) => all += n.unwrap(),
                Err(_) => break,
            }
        }
        all
    }

    /// What the server's side holds of `unread` bytes, which it wrote and
    /// the client `c` has not read. macOS makes a client's buffer larger than
    /// it asks for, so there what waits unread in the client's own socket is
    /// taken off: the rest is still with the server. The socket is asked
    /// until it gives the same number for a while.
    async fn waiting(c: &TcpStream, unread: usize) -> usize {
        #[cfg(target_vendor = "apple")]
        {
            let arrived = || {
                let v = option(c, libc::SOL_SOCKET, libc::SO_NREAD);
                v.expect("SO_NREAD of the client")[0] as usize
            };
            let until = Instant::now() + Duration::from_secs(10);
            let (mut last, mut same) = (arrived(), 0);
            while same < 5 {
                assert!(Instant::now() < until, "{last} bytes and still more");
                tokio::time::sleep(Duration::from_millis(20)).await;
                let now = arrived();
                same = if now == last { same + 1 } else { 0 };
                last = now;
            }
            unread.saturating_sub(last)
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = c;
            unread
        }
    }

    async fn read(c: &mut TcpStream, bytes: usize) {
        let mut buf = vec![0; 64 << 10];
        let mut left = bytes;
        while left > 0 {
            let most = left.min(buf.len());
            left -= c.read(&mut buf[..most]).await.unwrap();
        }
    }

    /// A client that takes much gets a wide connection while there is a
    /// place, until its next request; one that takes little gets none, and
    /// without a place the buffer stays small.
    #[tokio::test]
    async fn few_connections_are_wide_and_only_for_clients_that_read() {
        let wide = Arc::new(Semaphore::new(1));
        let (mut a, mut a_client, _listener) = pair(&wide).await;
        let unread = fill(&mut a).await;
        let waits = waiting(&a_client, unread).await;
        assert!(waits <= SEND_BUFFER && a.wide.is_none(), "{waits}");

        let more = 2 * WIDE_AFTER;
        let (wrote, ()) = tokio::join!(
            async {
                let part = vec![0; more];
                a.write_all(&part).await.unwrap();
                more + fill(&mut a).await
            },
            read(&mut a_client, more)
        );
        if a.wide.is_none() {
            // Linux before 5.14.
            assert!(widen(&a.open.as_ref().unwrap().0).is_err());
            return;
        }
        let waits = waiting(&a_client, unread + wrote - more).await;
        assert!(waits > SEND_BUFFER, "{waits}");

        // The place is taken.
        let (mut b, mut b_client, _listener) = pair(&wide).await;
        let (_, ()) = tokio::join!(
            async { b.write_all(&vec![0; more]).await.unwrap() },
            read(&mut b_client, more)
        );
        assert!(b.wide.is_none());
        let unread_b = fill(&mut b).await;
        let waits = waiting(&b_client, unread_b).await;
        assert!(waits <= SEND_BUFFER, "{waits}");

        // A request that comes before all of the reply has left changes
        // nothing; the next one ends it.
        let mut one = [0];
        a_client.write_all(b"x").await.unwrap();
        a.read_exact(&mut one).await.unwrap();
        assert!(a.wide.is_some());
        read(&mut a_client, unread + wrote - more).await;
        let until = Instant::now() + Duration::from_secs(10);
        while held(&a.open.as_ref().unwrap().0) > 0 {
            assert!(Instant::now() < until);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        a_client.write_all(b"x").await.unwrap();
        a.read_exact(&mut one).await.unwrap();
        assert!(a.wide.is_none() && wide.available_permits() == 1);
        // The client's side may take enough by now for the next reply to be
        // wide too. Without a place it shows that the buffer is small again.
        let _taken = wide.try_acquire().unwrap();
        let unread = fill(&mut a).await;
        let waits = waiting(&a_client, unread).await;
        assert!(waits <= SEND_BUFFER, "{waits}");
    }

    /// Nothing is held for a client that went away without reading.
    #[tokio::test]
    async fn a_reset_connection_holds_nothing() {
        let (mut a, mut a_client, _listener) = pair(&Arc::new(Semaphore::new(0))).await;
        fill(&mut a).await;
        read(&mut a_client, 1).await;
        let s = &a.open.as_ref().unwrap().0;
        assert!(held(s) > 0);
        drop(a_client);
        let until = Instant::now() + Duration::from_secs(10);
        while held(s) > 0 {
            assert!(Instant::now() < until, "{} bytes", held(s));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A connection that is being closed, by whichever side first, keeps its
    /// place until its client has read all of it.
    #[tokio::test]
    async fn a_closing_connection_keeps_its_place_until_it_is_read() {
        // Who ends its side, in order, and the state of macOS after it:
        // FIN_WAIT_1, CLOSING, LAST_ACK.
        for (ends, state_then) in [("s", 6), ("sc", 7), ("cs", 8)] {
            let (mut a, mut a_client, _listener) = pair(&Arc::new(Semaphore::new(0))).await;
            let places = Arc::new(Semaphore::new(1));
            a.open.as_mut().unwrap().1 = places.clone().try_acquire_owned().unwrap();
            let unread = fill(&mut a).await;
            for end in ends.chars() {
                match end {
                    's' => a.shutdown().await.unwrap(),
                    _ => a_client.shutdown().await.unwrap(),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let s = &a.open.as_ref().unwrap().0;
            #[cfg(target_vendor = "apple")]
            assert_eq!(state(s), Some(state_then), "{ends}");
            #[cfg(not(target_vendor = "apple"))]
            let _: u8 = state_then;
            assert!(held(s) > 0, "{ends}");
            drop(a);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(places.available_permits(), 0, "{ends}");
            read(&mut a_client, unread).await;
            assert_eq!(a_client.read(&mut [0]).await.unwrap(), 0, "{ends}");
            let free = tokio::time::timeout(Duration::from_secs(10), places.acquire()).await;
            assert!(free.is_ok(), "{ends}");
        }
    }

    /// A wide connection that the server closes keeps its wide place until
    /// the kernel holds nothing more of it.
    #[tokio::test]
    async fn a_closed_wide_connection_keeps_its_place_until_it_is_read() {
        let wide = Arc::new(Semaphore::new(1));
        let (mut a, mut a_client, _listener) = pair(&wide).await;
        let part = 2 * WIDE_AFTER;
        let (_, ()) = tokio::join!(
            async { a.write_all(&vec![0; part]).await.unwrap() },
            read(&mut a_client, part)
        );
        if a.wide.is_none() {
            // Linux before 5.14.
            assert!(widen(&a.open.as_ref().unwrap().0).is_err());
            return;
        }
        let unread = fill(&mut a).await;
        drop(a);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(wide.available_permits(), 0);
        read(&mut a_client, unread).await;
        let free = tokio::time::timeout(Duration::from_secs(10), wide.acquire()).await;
        assert!(free.is_ok());
    }
}
