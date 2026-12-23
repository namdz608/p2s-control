//! TLS for a printer that presents its own certificate, trusted by fingerprint instead of by CA.
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

/// Same format as Node's `fingerprint256`, so saved pins keep working.
pub fn fingerprint(der: &[u8]) -> String {
    let bytes: Vec<String> = Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect();
    bytes.join(":")
}

pub fn pem(der: &[u8]) -> String {
    let encoded = STANDARD.encode(der);
    let lines: Vec<&str> =
        encoded.as_bytes().chunks(64).map(|line| std::str::from_utf8(line).unwrap_or("")).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

/// Accepts one device certificate: the pinned one, or the first one seen when nothing is pinned.
#[derive(Debug)]
pub struct DeviceVerifier {
    provider: Arc<CryptoProvider>,
    pinned: Option<String>,
    seen: OnceLock<Vec<u8>>,
}

impl DeviceVerifier {
    pub fn certificate(&self) -> Option<&[u8]> {
        self.seen.get().map(Vec::as_slice)
    }
    /// True when the printer showed a certificate other than the pinned one.
    pub fn changed(&self) -> bool {
        matches!((&self.pinned, self.certificate()), (Some(pin), Some(der)) if *pin != fingerprint(der))
    }
}

impl ServerCertVerifier for DeviceVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let first = self.seen.get_or_init(|| end_entity.to_vec());
        if first.as_slice() != end_entity.as_ref() || self.changed() {
            return Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure));
        }
        Ok(ServerCertVerified::assertion())
    }

    // The signature proves the printer holds the private key of that certificate.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// The HTTP client uses the process-wide provider. Call once before creating it.
pub fn install_provider() {
    #[allow(deprecated)]
    let _ = ring::default_provider().install_default();
}

/// One config per connection. FTPS data channels share it, so they resume the control session.
pub fn client(pinned: Option<String>) -> Result<(Arc<ClientConfig>, Arc<DeviceVerifier>), Error> {
    // ring has no post-quantum key exchange, which keeps the ClientHello small for printer firmware.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let verifier = Arc::new(DeviceVerifier { provider: provider.clone(), pinned, seen: OnceLock::new() });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    Ok((Arc::new(config), verifier))
}
