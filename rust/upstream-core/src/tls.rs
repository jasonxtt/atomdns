//! rustls client configurations. The system trust store is loaded once per
//! process and shared; `insecure_skip_verify` skips only the certificate chain
//! and name checks, never the handshake signature proof.

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};

use crate::UpstreamConfig;

fn system_roots() -> Result<Arc<RootCertStore>, String> {
    static ROOTS: OnceLock<Result<Arc<RootCertStore>, String>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let loaded = rustls_native_certs::load_native_certs();
            let mut roots = RootCertStore::empty();
            let (_, _) = roots.add_parsable_certificates(loaded.certs);
            if roots.is_empty() {
                return Err("system trust store could not provide usable roots".to_owned());
            }
            Ok(Arc::new(roots))
        })
        .clone()
}

/// The TLS client configuration of an upstream, advertising `alpn`.
pub(crate) fn client(config: &UpstreamConfig, alpn: &[&[u8]]) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?;
    let mut tls = if config.insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureVerifier(
                provider.signature_verification_algorithms,
            )))
            .with_no_client_auth()
    } else {
        let roots = match &config.roots {
            Some(roots) => Arc::clone(roots),
            None => system_roots()?,
        };
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    // RFC 7858 defines no ALPN for DNS over TLS.
    tls.alpn_protocols = alpn
        .iter()
        .filter(|p| **p != b"dot")
        .map(|p| p.to_vec())
        .collect();
    tls.enable_early_data = false;
    Ok(Arc::new(tls))
}

/// The server name a handshake is authenticated against: a DNS name (sent as
/// SNI) or an IP literal (checked against IP SANs).
pub(crate) fn server_name(host: &str) -> Result<ServerName<'static>, String> {
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = literal.parse::<std::net::IpAddr>() {
        return Ok(ServerName::from(ip));
    }
    ServerName::try_from(literal.to_owned())
        .map_err(|_| format!("invalid TLS server name {host:?}"))
}

#[derive(Debug)]
struct InsecureVerifier(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for InsecureVerifier {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}
