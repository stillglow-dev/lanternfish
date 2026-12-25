//! Reads one HTTP/1.1 answer from a connection that the server closes, and
//! says whether it is whole.
//!
//! A server that refuses early (413) may close before the whole request is
//! written, and that resets the connection. The answer counts all the same if
//! nothing of it is missing, by its `Content-Length` or its last chunk.

use std::io::{ErrorKind, Read};

/// The head and the body of the answer to a request with this method, or what
/// is wrong with it.
pub fn read(from: &mut impl Read, method: &str) -> Result<(String, Vec<u8>), String> {
    let mut raw = Vec::new();
    let end = from.read_to_end(&mut raw);
    if let Err(e) = &end
        && e.kind() != ErrorKind::ConnectionReset
    {
        return Err(format!("{e} after {} bytes", raw.len()));
    }
    let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(format!("no whole head in {} bytes ({end:?})", raw.len()));
    };
    let head = String::from_utf8(raw[..at].to_vec()).map_err(|e| e.to_string())?;
    let body = &raw[at + 4..];
    let field = |name: &str| {
        let mut fields = head.split("\r\n").skip(1).filter_map(|l| l.split_once(':'));
        let field = fields.find(|(k, _)| k.trim().eq_ignore_ascii_case(name));
        field.map(|(_, v)| v.trim().to_string())
    };
    let status = head.split(' ').nth(1).unwrap_or_default();
    if method == "HEAD" || matches!(status, "204" | "304") {
        return match body.is_empty() {
            true => Ok((head, Vec::new())),
            false => Err(format!("{} bytes where no body can be", body.len())),
        };
    }
    if field("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let body = dechunk(body).ok_or_else(|| format!("the last chunk is missing ({end:?})"))?;
        return Ok((head, body));
    }
    match field("content-length") {
        Some(n) if n.parse() == Ok(body.len()) => Ok((head, body.to_vec())),
        Some(n) => Err(format!("{} of {n} bytes of the body ({end:?})", body.len())),
        // Only the end of the connection says that this is all.
        None if end.is_ok() => Ok((head, body.to_vec())),
        None => Err(format!("a body without a length, and {end:?}")),
    }
}

/// `None` if the chunks do not end as they have to.
fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let nl = b.windows(2).position(|w| w == b"\r\n")?;
        let n = usize::from_str_radix(std::str::from_utf8(&b[..nl]).ok()?.trim(), 16).ok()?;
        b = &b[nl + 2..];
        if n == 0 {
            return b.ends_with(b"\r\n").then_some(out);
        }
        out.extend_from_slice(b.get(..n)?);
        b = b.get(n..)?.strip_prefix(b"\r\n")?;
    }
}
