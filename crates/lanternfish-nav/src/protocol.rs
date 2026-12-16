//! Worker frames on stdin and stdout (docs/design/nav.md §5). All integers
//! little-endian.
//!
//! ```text
//! handshake (worker -> parent, first frame): protocol u32, nav_scheme [u8; 32]
//! request   (parent -> worker): seq u64, grammar u8, len u32, content [len]
//! response  (worker -> parent): seq u64, parse_callbacks u64, len u32, record [len]
//! ```
//!
//! The parent trusts nothing a worker writes: a response whose length is
//! over [`MAX_RECORD_BYTES`], whose seq is not the one in flight, or whose
//! record does not decode against the content is malformed, and the
//! supervisor kills that worker.

use std::io::{self, Read, Write};

use crate::lang::Grammar;

/// The largest record a worker may send. A record has at most a few bytes
/// per content byte (each def, span or error costs at least two content
/// bytes and at most about ten record bytes), so this bounds any honest
/// record of a blob under the file limit with room to spare.
pub const MAX_RECORD_BYTES: u32 = 8 << 20;

/// The largest content the worker accepts in one request.
pub const MAX_CONTENT_BYTES: u32 = 64 << 20;

/// The handshake length in bytes.
pub const HANDSHAKE_LEN: usize = 4 + 32;

/// Write the handshake.
pub fn write_handshake(w: &mut impl Write, protocol: u32, scheme: &[u8; 32]) -> io::Result<()> {
    let mut b = [0u8; HANDSHAKE_LEN];
    b[..4].copy_from_slice(&protocol.to_le_bytes());
    b[4..].copy_from_slice(scheme);
    w.write_all(&b)?;
    w.flush()
}

/// Read the handshake: `(protocol, scheme)`.
pub fn read_handshake(r: &mut impl Read) -> io::Result<(u32, [u8; 32])> {
    let mut b = [0u8; HANDSHAKE_LEN];
    r.read_exact(&mut b)?;
    let protocol = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let mut scheme = [0u8; 32];
    scheme.copy_from_slice(&b[4..]);
    Ok((protocol, scheme))
}

/// Write one request.
pub fn write_request(w: &mut impl Write, seq: u64, g: Grammar, content: &[u8]) -> io::Result<()> {
    let len = u32::try_from(content.len())
        .ok()
        .filter(|&l| l <= MAX_CONTENT_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "content too large"))?;
    let mut h = [0u8; 13];
    h[..8].copy_from_slice(&seq.to_le_bytes());
    h[8] = g.code();
    h[9..].copy_from_slice(&len.to_le_bytes());
    w.write_all(&h)?;
    w.write_all(content)?;
    w.flush()
}

/// One request as the worker reads it.
#[derive(Debug)]
pub struct Request {
    pub seq: u64,
    pub grammar: Grammar,
    pub content: Vec<u8>,
}

/// Read one request. `Ok(None)` on a clean end of input (the parent closed
/// stdin to retire the worker).
pub fn read_request(r: &mut impl Read) -> io::Result<Option<Request>> {
    let mut h = [0u8; 13];
    if !read_exact_or_eof(r, &mut h)? {
        return Ok(None);
    }
    let seq = u64::from_le_bytes(h[..8].try_into().expect("8 bytes"));
    let grammar = Grammar::from_code(h[8])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown grammar"))?;
    let len = u32::from_le_bytes(h[9..].try_into().expect("4 bytes"));
    if len > MAX_CONTENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "content too large",
        ));
    }
    let mut content = vec![0u8; len as usize];
    r.read_exact(&mut content)?;
    Ok(Some(Request {
        seq,
        grammar,
        content,
    }))
}

/// Write one response.
pub fn write_response(
    w: &mut impl Write,
    seq: u64,
    parse_callbacks: u64,
    record: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(record.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "record too large"))?;
    let mut h = [0u8; 20];
    h[..8].copy_from_slice(&seq.to_le_bytes());
    h[8..16].copy_from_slice(&parse_callbacks.to_le_bytes());
    h[16..].copy_from_slice(&len.to_le_bytes());
    w.write_all(&h)?;
    w.write_all(record)?;
    w.flush()
}

/// One response as the parent reads it (not yet validated).
#[derive(Debug)]
pub struct Response {
    pub seq: u64,
    pub parse_callbacks: u64,
    pub record: Vec<u8>,
}

/// Read one response, refusing a length over [`MAX_RECORD_BYTES`] before
/// allocating.
pub fn read_response(r: &mut impl Read) -> io::Result<Response> {
    let mut h = [0u8; 20];
    r.read_exact(&mut h)?;
    let seq = u64::from_le_bytes(h[..8].try_into().expect("8 bytes"));
    let parse_callbacks = u64::from_le_bytes(h[8..16].try_into().expect("8 bytes"));
    let len = u32::from_le_bytes(h[16..].try_into().expect("4 bytes"));
    if len > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record frame too large",
        ));
    }
    let mut record = vec![0u8; len as usize];
    r.read_exact(&mut record)?;
    Ok(Response {
        seq,
        parse_callbacks,
        record,
    })
}

/// `read_exact`, but a clean end of input before the first byte is
/// `Ok(false)`. An end of input inside the buffer is an error.
fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut at = 0;
    while at < buf.len() {
        match r.read(&mut buf[at..]) {
            Ok(0) if at == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut b = Vec::new();
        write_handshake(&mut b, 7, &[3; 32]).unwrap();
        write_request(&mut b, 9, Grammar::Go, b"package x").unwrap();
        write_response(&mut b, 9, 42, b"rec").unwrap();
        let mut r = &b[..];
        assert_eq!(read_handshake(&mut r).unwrap(), (7, [3; 32]));
        let q = read_request(&mut r).unwrap().unwrap();
        assert_eq!(
            (q.seq, q.grammar, &q.content[..]),
            (9, Grammar::Go, &b"package x"[..])
        );
        let p = read_response(&mut r).unwrap();
        assert_eq!(
            (p.seq, p.parse_callbacks, &p.record[..]),
            (9, 42, &b"rec"[..])
        );
        assert!(r.is_empty());
        assert!(read_request(&mut r).unwrap().is_none(), "clean EOF");
    }

    #[test]
    fn malformed_frames_are_errors() {
        let mut big = vec![0u8; 16];
        big.extend_from_slice(&(MAX_RECORD_BYTES + 1).to_le_bytes());
        assert!(read_response(&mut &big[..]).is_err());
        let mut b = Vec::new();
        write_request(&mut b, 1, Grammar::C, b"abc").unwrap();
        b[8] = 0; // unknown grammar
        assert!(read_request(&mut &b[..]).is_err());
        assert!(read_request(&mut &b[..5]).is_err(), "EOF inside a header");
    }
}
