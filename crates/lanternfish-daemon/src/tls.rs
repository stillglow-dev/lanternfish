//! In-process TLS for the daemon's listeners (`deploy.md` §3.1, threat
//! model G1).
//!
//! - rustls on the **ring** provider only, passed explicitly (never a
//!   process-default provider), so no aws-lc is linked.
//! - **TLS 1.3 only.** The workspace's rustls has no `tls12` feature, and
//!   turning it on would also widen the outbound REST client (ureq), so
//!   the listener stays 1.3-only (a deviation from DEP §3.1's "1.2 and
//!   1.3", recorded in the threat model).
//! - ALPN `http/1.1` only: the accept loop serves HTTP/1.1 and nothing
//!   else (security-gaps §2 item 5, O5).
//! - With `client_ca_file`, every client must present a certificate that
//!   chains to it; there is no "optional client certificate" mode.
//! - Material is read once, at start: rotation needs a restart.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use rustls::RootCertStore;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ServerConfig, WebPkiClientVerifier};

use crate::config::{TlsConfig, read_public_file, read_secret_file};

/// The one crypto provider of the daemon's TLS.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The protocol versions the listeners speak.
pub const VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// Read a PEM certificate chain (at least one certificate).
pub fn read_certs(what: &str, p: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = read_public_file(what, p)?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{what} {}: not PEM certificates: {e}", p.display()))?;
    ensure!(
        !certs.is_empty(),
        "{what} {} holds no PEM certificate",
        p.display()
    );
    Ok(certs)
}

/// The server-side TLS configuration of `[serve.tls]`. Every check
/// `check-config` can make happens here: file modes, PEM parsing, and
/// that the key belongs to the leaf certificate.
pub fn server_config(t: &TlsConfig) -> Result<Arc<ServerConfig>> {
    let certs = read_certs("cert_file", &t.cert_file)?;
    ensure!(
        t.key_file.is_absolute(),
        "key_file must be an absolute path"
    );
    let key_pem = read_secret_file(&t.key_file).context("key_file")?;
    // The error never quotes the file's bytes.
    let key = match PrivateKeyDer::from_pem_slice(&key_pem) {
        Ok(k) => k,
        Err(_) => bail!(
            "key_file {}: no PEM private key (PKCS#8, PKCS#1 or SEC1)",
            t.key_file.display()
        ),
    };
    drop(key_pem);
    let provider = provider();
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(VERSIONS)
        .context("TLS protocol versions")?;
    let builder = match &t.client_ca_file {
        Some(ca) => {
            let mut roots = RootCertStore::empty();
            for c in read_certs("client_ca_file", ca)? {
                roots
                    .add(c)
                    .with_context(|| format!("client_ca_file {}", ca.display()))?;
            }
            let v = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .context("client_ca_file")?;
            builder.with_client_cert_verifier(v)
        }
        None => builder.with_no_client_auth(),
    };
    // Refuse a key that is not the leaf's: rustls would otherwise fail
    // only at the first handshake.
    match rustls::sign::CertifiedKey::from_der(certs.clone(), key.clone_key(), &provider) {
        Ok(_) => {}
        Err(rustls::Error::InconsistentKeys(_)) => {
            bail!("key_file does not match the leaf certificate of cert_file")
        }
        Err(e) => bail!("cert_file and key_file: {e}"),
    }
    let mut cfg = builder
        .with_single_cert(certs, key)
        .context("cert_file and key_file")?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// [`server_config`]'s checks that read no secret, for a config validated
/// without its secrets ([`crate::config::Config::validate_without_secrets`]):
/// the certificates of `cert_file` and `client_ca_file` are read and
/// parsed, `key_file` is a secret, so only its path is checked. Left to
/// `run` and `check-config`: whether the key matches the leaf, and
/// building the client verifier from `client_ca_file` (a parseable file
/// it cannot use passes here).
pub fn check_without_key(t: &TlsConfig) -> Result<()> {
    read_certs("cert_file", &t.cert_file)?;
    ensure!(
        t.key_file.is_absolute(),
        "key_file must be an absolute path"
    );
    if let Some(ca) = &t.client_ca_file {
        read_certs("client_ca_file", ca)?;
    }
    Ok(())
}

/// A client verifier for `healthcheck`: it trusts exactly the leaf
/// certificate of `cert_file` (byte equality), so no name or chain check
/// is needed. The probe sends no credential.
#[derive(Debug)]
pub struct PinnedLeaf {
    leaf: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
}

impl PinnedLeaf {
    pub fn new(leaf: CertificateDer<'static>) -> Self {
        PinnedLeaf {
            leaf,
            provider: provider(),
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for PinnedLeaf {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.leaf.as_ref() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the server's certificate is not serve.tls.cert_file".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The `healthcheck` client configuration for a TLS operator listener.
pub fn pinned_client_config(t: &TlsConfig) -> Result<Arc<rustls::ClientConfig>> {
    ensure!(
        t.client_ca_file.is_none(),
        "the operator listener requires client certificates (serve.tls.client_ca_file): \
         healthcheck cannot probe it; keep [ops] on loopback without TLS for the probe"
    );
    let leaf = read_certs("cert_file", &t.cert_file)?
        .into_iter()
        .next()
        .context("cert_file")?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(VERSIONS)
        .context("TLS protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedLeaf::new(leaf)))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}
