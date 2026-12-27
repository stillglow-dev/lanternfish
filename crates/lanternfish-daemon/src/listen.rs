//! The daemon's accept loop (`deploy.md` §3.2, security-gaps §2 item 5,
//! threat model G2). Every listener of `run` (query and ops) goes through
//! it; a receiver wired later must too.
//!
//! - **Connection cap.** A permit is taken **before** `accept()`, so a
//!   connection over `max_connections` waits in the kernel's accept
//!   backlog; it is never answered with an error.
//! - **TLS handshake** (when configured) runs in the connection's task
//!   under the header-read timeout, so a stalled ClientHello holds one
//!   permit for at most that long and never blocks the accept loop.
//! - **HTTP/1.1 only** (hyper's http1 server: no h2, no h2c, no upgrades).
//! - **Header-read timeout**: hyper's, armed whenever it waits for a
//!   request head (including the first, before any byte arrives).
//! - **Idle timeout**: a deadline on the connection's I/O that is armed
//!   only while no request is in flight; it also bounds a client that
//!   stops reading a response.
//! - **Request timeout**: from the request head to the response head.
//!   On expiry the handler future is dropped (which cancels the tool
//!   call) and the client gets `503 {"error":{"code":"timeout",...}}`.
//! - **Body limit**: a `Content-Length` over `max_request_bytes` is
//!   refused with `413` before the router runs; the router enforces the
//!   same limit on bodies without a length.
//! - **Connection age**: every timeout above restarts with each request,
//!   so without an age limit a client that sends a cheap request (an
//!   unauthenticated `/healthz`) more often than the header-read timeout
//!   would keep its slot forever, and `max_connections` such sockets would
//!   lock every other client out. At `max_connection_age` (counted from
//!   accept) the connection stops keep-alive: an idle one closes at once,
//!   one with a request in flight closes after its response. A connection
//!   still open `request_timeout + idle_timeout` later (a client reading a
//!   response slowly enough to keep the idle deadline moving) is dropped;
//!   HTTP framing tells the client that the response was cut. A closed
//!   slot goes to the oldest connection in the backlog, so a reconnecting
//!   client queues behind the clients already waiting.
//! - **Unread replies**: the kernel holds a fixed amount per connection at
//!   most, and a closed connection keeps its permit until the client has
//!   that or `idle_timeout` passed ([`crate::unsent`]).
//! - **Requests not read yet**: the kernel holds a small fixed amount per
//!   connection, accepted or still in the backlog ([`bind`]).

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use hyper::service::Service;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{Semaphore, watch};
use tokio::time::{Instant, Sleep};
use tokio_rustls::TlsAcceptor;

use crate::config::LogLevel;
use crate::log;
use crate::unsent::{self, Accepted};

/// The effective limits of one listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: usize,
    pub header_read_timeout: Duration,
    pub request_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_request_bytes: usize,
    /// From accept: no keep-alive after this (module docs).
    pub max_connection_age: Duration,
}

/// The receive buffer of a connection: about the most Linux holds of what a
/// client has sent and the server has not read, its own cost included [T].
/// Linux starts a connection with as much, but would let it grow to several
/// megabytes. macOS holds more, see [`bind`].
pub const RECEIVE_BUFFER: usize = 128 << 10;

/// Connections that may wait to be accepted, as many as with
/// `TcpListener::bind`.
const BACKLOG: u32 = 128;

/// A listening socket with bounded receive buffers; only [`bind`] makes one.
#[derive(Debug)]
pub struct Bound(TcpListener);

impl Bound {
    /// The address it listens on.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// Listen on `addr`, with a receive buffer of [`RECEIVE_BUFFER`] for each
/// connection.
///
/// The size is set here and not at the accept: connections inherit it, so it
/// holds for one that still waits in the backlog, and the window a client is
/// offered is scaled for it from the first packet on (tcp(7): it has to be
/// set before `listen`). It also turns off the kernel's own sizing.
///
/// Before or after `bind` makes no difference: no client can connect until
/// `listen`. After `listen` it would: a client that connects in between is
/// offered the large window for good. No test holds that order. The listener
/// shows no trace of it afterwards, and a client seldom comes in between: on
/// Linux, with clients that connected without a pause, 2 or 3 of 20,000
/// listeners had one with a large window.
pub fn bind(addr: SocketAddr) -> io::Result<Bound> {
    let s = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    s.set_reuseaddr(true)?;
    // Linux takes twice what it is asked for. macOS takes what it is asked
    // for, and lets a full buffer grow by some 16 segments at a time: little
    // on a network, a few hundred KiB on the loopback interface.
    s.set_recv_buffer_size((RECEIVE_BUFFER / 2) as u32)?;
    s.bind(addr)?;
    s.listen(BACKLOG).map(Bound)
}

/// One listener: where it accepts, what it serves, how.
#[derive(Debug)]
pub struct Listener {
    /// For logs (`query`, `ops`).
    pub name: &'static str,
    pub tcp: Bound,
    pub app: Router,
    pub limits: Limits,
    pub tls: Option<Arc<rustls::ServerConfig>>,
}

/// Serve until `shutdown` resolves, then stop accepting, let every open
/// connection finish its in-flight request (graceful shutdown), and
/// return once all are closed. The caller bounds the wait.
pub async fn serve(l: Listener, shutdown: impl Future<Output = ()> + Send) {
    let Listener {
        name,
        tcp: Bound(tcp),
        app,
        limits,
        tls,
    } = l;
    let limits = Arc::new(limits);
    let tls = tls.map(TlsAcceptor::from);
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let wide = unsent::wide_places();
    let (closing_tx, closing_rx) = watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        // The permit first: over the cap, connections wait in the backlog.
        let permit = tokio::select! {
            p = permits.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
            _ = &mut shutdown => break,
        };
        let (stream, _) = tokio::select! {
            r = tcp.accept() => match r {
                Ok(s) => s,
                Err(e) => {
                    // EMFILE and friends: log, back off, keep serving.
                    log::event(
                        LogLevel::Warn,
                        "serve",
                        "accept_failed",
                        &[("listener", Value::from(name)), ("error", Value::from(e.to_string()))],
                    );
                    drop(permit);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        let _ = stream.set_nodelay(true);
        // The permit goes with the socket: free when the kernel holds
        // nothing more of it. Fails only when the client is gone already.
        let Ok(stream) = Accepted::new(
            stream,
            permit,
            limits.idle_timeout,
            closing_rx.clone(),
            wide.clone(),
        ) else {
            continue;
        };
        let (app, limits, tls, closing) =
            (app.clone(), limits.clone(), tls.clone(), closing_rx.clone());
        let born = Instant::now();
        tokio::spawn(async move {
            match tls {
                None => connection(stream, app, &limits, born, closing).await,
                Some(acc) => {
                    let hs = tokio::time::timeout(limits.header_read_timeout, acc.accept(stream));
                    if let Ok(Ok(s)) = hs.await {
                        connection(s, app, &limits, born, closing).await;
                    }
                }
            }
        });
    }
    drop(tcp);
    let _ = closing_tx.send(true);
    // Every connection holds a permit until it is closed.
    let _ = permits.acquire_many(limits.max_connections as u32).await;
}

/// Serve one connection (after the TLS handshake, if any), accepted at
/// `born`.
async fn connection<S>(
    io: S,
    app: Router,
    limits: &Limits,
    born: Instant,
    mut closing: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let in_flight = Arc::new(AtomicUsize::new(0));
    let io = TokioIo::new(IdleIo::new(io, limits.idle_timeout, in_flight.clone()));
    let svc = Guarded {
        inner: TowerToHyperService::new(app),
        in_flight,
        request_timeout: limits.request_timeout,
        max_bytes: limits.max_request_bytes,
    };
    let mut b = hyper::server::conn::http1::Builder::new();
    b.timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .keep_alive(true)
        .max_headers(100);
    let conn = b.serve_connection(io, svc);
    tokio::pin!(conn);
    if *closing.borrow() {
        conn.as_mut().graceful_shutdown();
    }
    // The age limit, then the hard limit (module docs).
    let aged = tokio::time::sleep_until(born + limits.max_connection_age);
    let dead = tokio::time::sleep_until(
        born + limits.max_connection_age + limits.request_timeout + limits.idle_timeout,
    );
    tokio::pin!(aged, dead);
    let mut aging = true;
    loop {
        tokio::select! {
            _ = conn.as_mut() => break,
            _ = &mut aged, if aging => {
                aging = false;
                conn.as_mut().graceful_shutdown();
            }
            // Dropping the connection closes the socket.
            _ = &mut dead => break,
            r = closing.changed() => {
                conn.as_mut().graceful_shutdown();
                if r.is_err() {
                    // The loop is gone; finish without listening further.
                    let _ = conn.as_mut().await;
                    break;
                }
            }
        }
    }
}

fn error(status: StatusCode, code: &str, detail: String) -> Response<Body> {
    let body =
        serde_json::to_vec(&json!({"error": {"code": code, "detail": detail}})).unwrap_or_default();
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // The connection may hold an unread body: do not reuse it.
    r.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    r
}

/// The router behind the request timeout, the body pre-check and the
/// in-flight count.
#[derive(Debug, Clone)]
struct Guarded {
    inner: TowerToHyperService<Router>,
    in_flight: Arc<AtomicUsize>,
    request_timeout: Duration,
    max_bytes: usize,
}

/// Decrements the in-flight count when the request's future ends.
struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Service<Request<Incoming>> for Guarded {
    type Response = Response<Body>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Self::Error>> + Send>>;

    fn call(&self, req: Request<Incoming>) -> Self::Future {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = InFlight(self.in_flight.clone());
        let (max, timeout) = (self.max_bytes, self.request_timeout);
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if declared.is_some_and(|n| n > max as u64) {
            return Box::pin(async move {
                drop(guard);
                Ok(error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "cap",
                    format!("request body over {max} bytes"),
                ))
            });
        }
        let fut = self.inner.call(req);
        Box::pin(async move {
            let r = match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(never)) => match never {},
                Err(_) => error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "timeout",
                    format!(
                        "the request took over {} s; narrow it or retry",
                        timeout.as_secs()
                    ),
                ),
            };
            drop(guard);
            Ok(r)
        })
    }
}

/// I/O with an idle deadline: it is pushed back by every read or write
/// that makes progress, and enforced only while no request is in flight
/// (a long tool call is the request timeout's business).
struct IdleIo<S> {
    inner: S,
    idle: Duration,
    deadline: Pin<Box<Sleep>>,
    in_flight: Arc<AtomicUsize>,
}

impl<S> IdleIo<S> {
    fn new(inner: S, idle: Duration, in_flight: Arc<AtomicUsize>) -> Self {
        IdleIo {
            inner,
            idle,
            deadline: Box::pin(tokio::time::sleep(idle)),
            in_flight,
        }
    }

    fn progress(&mut self) {
        let at = Instant::now() + self.idle;
        self.deadline.as_mut().reset(at);
    }

    /// `Ready(Err)` once the deadline passed with nothing in flight.
    fn expired(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Error> {
        if self.in_flight.load(Ordering::SeqCst) > 0 {
            return Poll::Pending;
        }
        ready!(self.deadline.as_mut().poll(cx));
        Poll::Ready(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "idle connection",
        ))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for IdleIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        match Pin::new(&mut me.inner).poll_read(cx, buf) {
            Poll::Ready(r) => {
                me.progress();
                Poll::Ready(r)
            }
            Poll::Pending => me.expired(cx).map(Err),
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for IdleIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        match Pin::new(&mut me.inner).poll_write(cx, buf) {
            Poll::Ready(r) => {
                me.progress();
                Poll::Ready(r)
            }
            Poll::Pending => me.expired(cx).map(Err),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        match Pin::new(&mut me.inner).poll_flush(cx) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => me.expired(cx).map(Err),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        match Pin::new(&mut me.inner).poll_shutdown(cx) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => me.expired(cx).map(Err),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        match Pin::new(&mut me.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(r) => {
                me.progress();
                Poll::Ready(r)
            }
            Poll::Pending => me.expired(cx).map(Err),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Listeners on IPv4 and IPv6. A machine without IPv6 leaves that one out
    /// and says so, in the words that the gate counts as a skipped test.
    fn listeners() -> Vec<Bound> {
        let mut all = vec![bind("127.0.0.1:0".parse().unwrap()).unwrap()];
        match bind("[::1]:0".parse().unwrap()) {
            Ok(l) => all.push(l),
            Err(e) => eprintln!("skipped: IPv6, no listener on ::1: {e}"),
        }
        all
    }

    /// A client that holds little of what it has to send.
    async fn connect(to: SocketAddr) -> TcpStream {
        let s = if to.is_ipv4() {
            TcpSocket::new_v4().unwrap()
        } else {
            TcpSocket::new_v6().unwrap()
        };
        s.set_send_buffer_size(4096).unwrap();
        s.connect(to).await.unwrap()
    }

    /// The largest window the peer of `s` can ever offer it: the scale it
    /// announced with its first packet, and a field of 16 bits.
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[allow(unsafe_code)]
    fn largest_window(s: &TcpStream) -> usize {
        use std::os::fd::AsRawFd;
        // The start of `tcp_info`, or of `tcp_connection_info`.
        #[cfg(target_os = "linux")]
        let (option, scale) = (libc::TCP_INFO, |v: [u8; 8]| v[6] & 0xf);
        #[cfg(target_vendor = "apple")]
        let (option, scale) = (libc::TCP_CONNECTION_INFO, |v: [u8; 8]| v[1]);
        let mut v = [0u8; 8];
        let mut len = size_of_val(&v) as libc::socklen_t;
        // SAFETY: the descriptor is open while `s` lives; the kernel writes
        // at most `len` bytes to `v`, which any bytes are valid for.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::IPPROTO_TCP,
                option,
                v.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        assert_eq!((r, len), (0, 8));
        65_535 << scale(v)
    }

    /// No client is offered a window of megabytes, whether its connection is
    /// accepted or waits. (macOS never announces a scale below 3.)
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[tokio::test]
    async fn the_window_a_client_is_offered_is_small() {
        for l in listeners() {
            let to = l.local_addr().unwrap();
            let c = connect(to).await;
            assert!(largest_window(&c) <= 65_535 << 3, "{to} waiting");
            let _s = l.0.accept().await.unwrap();
            assert!(largest_window(&c) <= 65_535 << 3, "{to}");
        }
    }

    /// Send until the kernel takes no more for a while: how much it took.
    async fn fill(c: &mut TcpStream) -> usize {
        let mut all = 0;
        while let Ok(n) =
            tokio::time::timeout(Duration::from_millis(500), c.write(&[b'x'; 4096])).await
        {
            all += n.unwrap();
            assert!(all < 64 << 20);
        }
        all
    }

    /// What the server does not read stays small: of a connection that
    /// waits, and of one whose requests were read quickly before.
    #[tokio::test]
    async fn the_kernel_holds_little_of_what_is_not_read() {
        // The segments of the loopback interface are large, and macOS adds
        // some of them to a full buffer.
        let most = if cfg!(target_os = "linux") { 2 } else { 6 } * RECEIVE_BUFFER;
        for l in listeners() {
            let to = l.local_addr().unwrap();
            let mut c = connect(to).await;
            let waits = fill(&mut c).await;
            assert!(waits <= most, "{to}: {waits} waiting");

            let (mut s, _) = l.0.accept().await.unwrap();
            let more = 8 << 20;
            let mut buf = vec![0; 64 << 10];
            let part = vec![b'x'; more];
            let read = async {
                let mut left = waits + more;
                while left > 0 {
                    let n = s.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    left -= n;
                }
            };
            let (sent, ()) = tokio::join!(c.write_all(&part), read);
            sent.unwrap();
            let unread = fill(&mut c).await;
            assert!(unread <= most, "{to}: {unread}");
        }
    }
}
