//! OAuth 2.0 Protected Resource Metadata (RFC 9728) for the MCP resource,
//! and the bearer challenge that points at it (design p5-server §9.1).
//!
//! The server is a resource server only: it names the one configured
//! issuer as the authorization server and mints nothing.
//!
//! - **Fixed.** The document, the paths it is served at and the challenge
//!   are computed once from configuration, never from a request header:
//!   every caller gets the same bytes, whatever its `Host`,
//!   `X-Forwarded-*`, `Origin` or `Authorization`.
//! - **Minimal.** The document holds `resource` and
//!   `authorization_servers` and nothing else.
//! - **Path.** RFC 9728 §3.1 inserts the well-known suffix between the
//!   resource's host and path (`https://h/mcp` has its metadata at
//!   `/.well-known/oauth-protected-resource/mcp`), and that is the only
//!   path served. The root `/.well-known/oauth-protected-resource` is the
//!   metadata location of `https://h`, not of `https://h/mcp`: a copy there
//!   would carry a `resource` that RFC 9728 §3.3 tells clients to discard,
//!   and MCP clients without a challenge try the path-inserted URL first.
//!   For a path-bearing resource the root answers as any unknown path.
//! - **Challenge.** `Bearer resource_metadata="<absolute metadata URL>"`
//!   (RFC 9728 §5.1), one constant for every 401.

use axum::http::HeaderValue;
use serde_json::json;

/// The RFC 9728 well-known suffix.
pub const WELL_KNOWN: &str = "/.well-known/oauth-protected-resource";

/// The precomputed metadata document, its paths and the challenge.
#[derive(Debug, Clone)]
pub struct ResourceMetadata {
    resource: String,
    url: String,
    paths: Vec<String>,
    body: Vec<u8>,
    challenge: HeaderValue,
}

impl ResourceMetadata {
    /// The metadata of `resource` (an `https://` URL without userinfo,
    /// query or fragment: the URL MCP clients use) with `issuer` as its
    /// one authorization server.
    pub fn new(resource: &str, issuer: &str) -> Result<ResourceMetadata, String> {
        let (authority, path) = parse_resource(resource)?;
        // RFC 9728 §3.1: a terminating slash is removed before the
        // well-known suffix is inserted.
        let path = path.trim_end_matches('/');
        let paths = vec![format!("{WELL_KNOWN}{path}")];
        let url = format!("https://{authority}{WELL_KNOWN}{path}");
        let challenge = HeaderValue::from_str(&format!("Bearer resource_metadata=\"{url}\""))
            .map_err(|_| format!("resource {resource:?}: not usable in a header"))?;
        // `scopes_supported` is left out on purpose (optional in RFC 9728;
        // D54): clients get no scope hint. The CORS headers of this one
        // document are set where it is served (`http::with_resource_metadata`).
        let body = serde_json::to_vec(&json!({
            "resource": resource,
            "authorization_servers": [issuer],
        }))
        .map_err(|e| e.to_string())?;
        Ok(ResourceMetadata {
            resource: resource.to_string(),
            url,
            paths,
            body,
            challenge,
        })
    }

    /// The resource identifier, as configured.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// The absolute metadata URL the challenge names.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The listener paths that serve the document: the RFC 9728 §3.1
    /// path-inserted location only.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The document's bytes (`application/json`).
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The `WWW-Authenticate` value of every 401.
    pub fn challenge(&self) -> &HeaderValue {
        &self.challenge
    }
}

/// `(authority, path)` of a resource identifier. Strict on purpose: the
/// value goes into a quoted header parameter and a router path, so only
/// RFC 3986 unreserved characters and `/` are allowed in the path, and the
/// authority is a host name, an IPv4 address or a bracketed IPv6 address
/// with an optional port.
fn parse_resource(s: &str) -> Result<(&str, &str), String> {
    let bad = |why: &str| format!("resource {s:?}: {why}");
    let rest = s
        .strip_prefix("https://")
        .ok_or_else(|| bad("must be an https:// URL"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(bad("no host"));
    }
    if !authority
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':' | b'[' | b']'))
    {
        return Err(bad(
            "the host may not carry userinfo, a query, a fragment or other characters",
        ));
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => {
            let (h, after) = v6.split_once(']').ok_or_else(|| bad("bad IPv6 host"))?;
            if h.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(bad("bad IPv6 host"));
            }
            check_port(after, &bad)?;
            h
        }
        None => {
            let (h, port) = match authority.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            if let Some(p) = port {
                check_port(&format!(":{p}"), &bad)?;
            }
            if h.is_empty() || h.contains(['[', ']']) {
                return Err(bad("bad host"));
            }
            h
        }
    };
    if host.is_empty() {
        return Err(bad("no host"));
    }
    // A DNS name or IPv4 address (IPv6 was parsed above): at most 253
    // bytes, labels of 1 to 63 bytes that neither start nor end with '-'.
    if !authority.starts_with('[')
        && (host.len() > 253
            || host
                .split('.')
                .any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-')))
    {
        return Err(bad(
            "the host must be a DNS name or an IPv4 address (no empty labels, labels of at most \
             63 bytes that do not start or end with '-', at most 253 bytes)",
        ));
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/'))
    {
        return Err(bad(
            "the path may hold only letters, digits, '-', '.', '_', '~' and '/' (no query, \
             fragment or percent-encoding)",
        ));
    }
    let trimmed = path.trim_end_matches('/');
    if !trimmed.is_empty()
        && trimmed[1..]
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(bad("the path may not hold empty, '.' or '..' segments"));
    }
    if path.len() > 1 && path.ends_with("//") {
        return Err(bad("the path may not end in an empty segment"));
    }
    Ok((authority, path))
}

fn check_port(after: &str, bad: &dyn Fn(&str) -> String) -> Result<(), String> {
    if after.is_empty() {
        return Ok(());
    }
    let p = after.strip_prefix(':').ok_or_else(|| bad("bad port"))?;
    if p.is_empty()
        || !p.bytes().all(|b| b.is_ascii_digit())
        || p.parse::<u16>().ok().filter(|n| *n != 0).is_none()
    {
        return Err(bad("bad port"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const ISS: &str = "https://idp.example.test/realms/r";

    #[test]
    fn document_paths_and_challenge() {
        let m = ResourceMetadata::new("https://search.example.test/mcp", ISS).unwrap();
        let v: Value = serde_json::from_slice(m.body()).unwrap();
        assert_eq!(
            v,
            json!({"resource": "https://search.example.test/mcp",
                   "authorization_servers": [ISS]})
        );
        assert_eq!(v.as_object().unwrap().len(), 2, "nothing else");
        // Only the path-inserted location: the root belongs to
        // `https://search.example.test` (RFC 9728 §3.3).
        assert_eq!(m.paths(), ["/.well-known/oauth-protected-resource/mcp"]);
        assert_eq!(
            m.url(),
            "https://search.example.test/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(
            m.challenge().to_str().unwrap(),
            "Bearer resource_metadata=\
             \"https://search.example.test/.well-known/oauth-protected-resource/mcp\""
        );
    }

    #[test]
    fn root_and_trailing_slash_and_ports() {
        for (r, path, url) in [
            (
                "https://h.example.test",
                WELL_KNOWN,
                "https://h.example.test/.well-known/oauth-protected-resource",
            ),
            (
                "https://h.example.test/",
                WELL_KNOWN,
                "https://h.example.test/.well-known/oauth-protected-resource",
            ),
            (
                "https://h.example.test:8443/lf/mcp/",
                "/.well-known/oauth-protected-resource/lf/mcp",
                "https://h.example.test:8443/.well-known/oauth-protected-resource/lf/mcp",
            ),
            (
                "https://[::1]:8443/mcp",
                "/.well-known/oauth-protected-resource/mcp",
                "https://[::1]:8443/.well-known/oauth-protected-resource/mcp",
            ),
        ] {
            let m = ResourceMetadata::new(r, ISS).unwrap();
            assert_eq!(m.paths(), [path], "{r}");
            assert_eq!(m.url(), url, "{r}");
            // The document keeps the identifier exactly as configured.
            assert_eq!(m.resource(), r);
        }
        for r in [
            "https://localhost/mcp",
            "https://127.0.0.1:8443/mcp",
            "https://a-b.example-1.test/mcp",
            "https://[2001:db8::1]/mcp",
        ] {
            assert!(ResourceMetadata::new(r, ISS).is_ok(), "{r:?} refused");
        }
    }

    #[test]
    fn refusals() {
        for r in [
            "",
            "http://h.example.test/mcp",
            "HTTPS://h.example.test/mcp",
            "https://",
            "https:///mcp",
            "https://user@h.example.test/mcp",
            "https://h.example.test/mcp?x=1",
            "https://h.example.test/mcp#f",
            "https://h.example.test/m\"cp",
            "https://h.example.test/m\\cp",
            "https://h.example.test/m cp",
            "https://h.example.test/m%41cp",
            "https://h.example.test/a//b",
            "https://h.example.test/a/../b",
            "https://h.example.test/./b",
            "https://h.example.test//",
            "https://h.example.test:0/mcp",
            "https://h.example.test:99999/mcp",
            "https://h.example.test:/mcp",
            "https://h.example.test:1:2/mcp",
            "https://[::1/mcp",
            "https://[nope]/mcp",
            "https://h\r\n.example.test/mcp",
            "https://h.example.test/mcp\n",
            "https://./mcp",
            "https://-/mcp",
            "https://a..b/mcp",
            "https://.h.example.test/mcp",
            "https://-h.example.test/mcp",
            "https://h-.example.test/mcp",
            "https://h.-example.test/mcp",
            format!("https://{}.test/mcp", "a".repeat(64)).as_str(),
            format!("https://{}test/mcp", "a.".repeat(126)).as_str(),
            "https://h.example.test./mcp",
        ] {
            assert!(ResourceMetadata::new(r, ISS).is_err(), "{r:?} accepted");
        }
    }
}
