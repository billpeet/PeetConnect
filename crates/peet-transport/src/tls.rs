//! TLS configuration.
//!
//! Both ends present a self-signed certificate made from their device key, and neither checks
//! it against any authority: over Tailscale, WireGuard has already authenticated the machine.
//! The certificates exist so each side learns the other's device key ([`crate::Connection::peer_key`]).
//! TLS 1.3's CertificateVerify proves the peer holds the private half, so a learned key can be
//! trusted as the peer's identity even though nobody signed the certificate.
//!
//! The host asks for a client certificate but does not require one, so a client without a key
//! (an older build) still connects, just without a device identity.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::identity::DeviceKey;
use crate::{Result, TransportError, SERVER_NAME};

/// Name in client certificates. Nothing checks it; it only has to be a valid DNS name.
const CLIENT_NAME: &str = "peetconnect-client.invalid";

fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

fn tls_err(e: impl std::fmt::Display) -> TransportError {
    TransportError::Tls(e.to_string())
}

/// A self-signed certificate for `name` carrying `key`, and the key in the form rustls takes.
pub(crate) fn certificate(
    key: &DeviceKey,
    name: &str,
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let der = key.pkcs8_der();
    let key_pair = rcgen::KeyPair::try_from(der.as_slice()).map_err(tls_err)?;
    let params = rcgen::CertificateParams::new(vec![name.to_string()]).map_err(tls_err)?;
    let cert = params.self_signed(&key_pair).map_err(tls_err)?;
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der));
    Ok((cert.der().clone(), private))
}

/// Server side: the host's certificate, and an optional client certificate.
pub(crate) fn server_config(key: &DeviceKey) -> Result<quinn::crypto::rustls::QuicServerConfig> {
    let provider = provider();
    let (cert, private) = certificate(key, SERVER_NAME)?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .with_client_cert_verifier(Arc::new(LearnClient { provider }))
        .with_single_cert(vec![cert], private)
        .map_err(tls_err)?;
    config.alpn_protocols = vec![peet_proto::ALPN.to_vec()];
    quinn::crypto::rustls::QuicServerConfig::try_from(config).map_err(tls_err)
}

/// Client side: accept any server certificate (see the module docs) and present our own.
pub(crate) fn client_config(key: &DeviceKey) -> Result<quinn::crypto::rustls::QuicClientConfig> {
    let provider = provider();
    let (cert, private) = certificate(key, CLIENT_NAME)?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LearnServer { provider }))
        .with_client_auth_cert(vec![cert], private)
        .map_err(tls_err)?;
    config.alpn_protocols = vec![peet_proto::ALPN.to_vec()];
    quinn::crypto::rustls::QuicClientConfig::try_from(config).map_err(tls_err)
}

/// The device key a quinn peer presented, once the handshake is done. `None` when it sent no
/// certificate (a client built before device keys) or a certificate without an Ed25519 key.
pub(crate) fn quinn_peer_key(connection: &quinn::Connection) -> Option<crate::PublicKey> {
    let identity = connection.peer_identity()?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    crate::PublicKey::from_certificate(certs.first()?)
}

fn verify_tls12(
    provider: &CryptoProvider,
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    rustls::crypto::verify_tls12_signature(
        message,
        cert,
        dss,
        &provider.signature_verification_algorithms,
    )
}

fn verify_tls13(
    provider: &CryptoProvider,
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
    rustls::crypto::verify_tls13_signature(
        message,
        cert,
        dss,
        &provider.signature_verification_algorithms,
    )
}

/// Accepts any server certificate; the handshake signature is still checked, so the key in it
/// is genuinely the server's.
#[derive(Debug)]
struct LearnServer {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for LearnServer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12(&self.provider, message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13(&self.provider, message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Asks for a client certificate, accepts any or none; as above, the signature is checked.
#[derive(Debug)]
struct LearnClient {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for LearnClient {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12(&self.provider, message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13(&self.provider, message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
