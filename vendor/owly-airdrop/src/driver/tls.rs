//! TLS for AirDrop: encryption only, no peer authentication (§6.1).
//!
//! Both sides offer TLS 1.2 and 1.3 and nothing older (TLS-1). The receiver
//! presents a self-signed certificate made once per install, and accepts
//! clients with or without a certificate (TLS-3). The sender checks no
//! hostname or chain and presents no certificate (TLS-2, TLS-3). Handshake
//! signatures are still verified, so a peer has to hold the key for the
//! certificate it shows.
//!
//! The crypto is rustls's process-wide default provider, which the
//! application installs, for example with
//! `rustls::crypto::ring::default_provider().install_default()`. The
//! receiver's own key is made and used with ring.

use std::io;
use std::path::Path;
use std::sync::Arc;

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme,
};

pub use rustls;

/// A certificate and its key.
#[derive(Debug)]
pub struct Identity {
    pub cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    /// Certificates that follow the leaf in the chain: an Apple ID certificate's intermediate
    /// (ID-5).
    intermediates: Vec<CertificateDer<'static>>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Identity {
            cert: self.cert.clone(),
            key: self.key.clone_key(),
            intermediates: self.intermediates.clone(),
        }
    }
}

const CERT_FILE: &str = "tls-cert.der";
const KEY_FILE: &str = "tls-key.der";

impl Identity {
    pub fn from_der(cert: Vec<u8>, key: Vec<u8>) -> Self {
        Self {
            cert: CertificateDer::from(cert),
            key: PrivatePkcs8KeyDer::from(key),
            intermediates: Vec::new(),
        }
    }

    /// Presents these DER certificates after the leaf: for an Apple ID certificate, the
    /// intermediate it was issued by (ID-5).
    pub fn with_intermediates(mut self, intermediates: Vec<Vec<u8>>) -> Self {
        self.intermediates = intermediates.into_iter().map(CertificateDer::from).collect();
        self
    }
    /// A fresh self-signed certificate on a P-256 key (TLS-2).
    pub fn generate() -> io::Result<Self> {
        let random = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random)
            .map_err(|_| io::Error::other("couldn't make a key"))?;
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &random)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let key = EcKey { key, random };
        let mut params = rcgen::CertificateParams::new(Vec::new()).map_err(io::Error::other)?;
        let mut serial = [0u8; 16];
        getrandom::fill(&mut serial).map_err(|e| io::Error::other(e.to_string()))?;
        // Positive, as DER integers for serial numbers must be.
        serial[0] &= 0x7f;
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Owly");
        let cert = params.self_signed(&key).map_err(io::Error::other)?;
        Ok(Identity {
            cert: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()),
            intermediates: Vec::new(),
        })
    }

    /// The identity stored in `dir`, made on first use. The key file is
    /// readable by its owner only.
    pub fn load_or_generate(dir: &Path) -> io::Result<Self> {
        let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        match (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            (Ok(cert), Ok(key)) => Ok(Identity {
                cert: CertificateDer::from(cert),
                key: PrivatePkcs8KeyDer::from(key),
                intermediates: Vec::new(),
            }),
            _ => {
                let identity = Self::generate()?;
                std::fs::create_dir_all(dir)?;
                write_private(&key_path, identity.key.secret_pkcs8_der())?;
                std::fs::write(&cert_path, identity.cert.as_ref())?;
                Ok(identity)
            }
        }
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }

    /// The certificate chain to present: the leaf, then its intermediates (ID-5).
    fn chain(&self) -> Vec<CertificateDer<'static>> {
        let mut chain = vec![self.cert.clone()];
        chain.extend(self.intermediates.iter().cloned());
        chain
    }
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)
}

/// A P-256 key that signs for rcgen without rcgen's own crypto backend.
struct EcKey {
    key: EcdsaKeyPair,
    random: SystemRandom,
}

impl rcgen::PublicKeyData for EcKey {
    /// The uncompressed point, as SubjectPublicKeyInfo carries it.
    fn der_bytes(&self) -> &[u8] {
        self.key.public_key().as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for EcKey {
    /// ECDSA over SHA-256, DER-encoded.
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let signature = self.key.sign(&self.random, msg);
        Ok(signature.map_err(|_| rcgen::Error::RemoteKeyError)?.as_ref().to_vec())
    }
}

fn provider() -> io::Result<Arc<CryptoProvider>> {
    CryptoProvider::get_default().cloned().ok_or_else(|| {
        io::Error::other("no rustls crypto provider installed; the application has to install one")
    })
}

/// TLS-1: 1.2 and 1.3 only. rustls has nothing older.
pub const VERSIONS: &[&rustls::SupportedProtocolVersion] =
    &[&rustls::version::TLS13, &rustls::version::TLS12];

/// The receiver's configuration.
pub fn server_config(identity: &Identity) -> io::Result<Arc<ServerConfig>> {
    let provider = provider()?;
    let verifier = Arc::new(AnyClient(provider.signature_verification_algorithms));
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(VERSIONS)
        .map_err(io::Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.chain(), identity.key())
        .map_err(io::Error::other)?;
    Ok(Arc::new(config))
}

/// The sender's configuration. `identity` is a client certificate to
/// present; senders don't need one (TLS-3), it's there for tests.
pub fn client_config(identity: Option<&Identity>) -> io::Result<Arc<ClientConfig>> {
    client_config_with_versions(identity, VERSIONS)
}

/// A sender configuration offering only some of [`VERSIONS`], for tests.
#[doc(hidden)]
pub fn client_config_with_versions(
    identity: Option<&Identity>,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> io::Result<Arc<ClientConfig>> {
    let provider = provider()?;
    let verifier = Arc::new(AnyServer(provider.signature_verification_algorithms));
    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let config = match identity {
        Some(identity) => builder
            .with_client_auth_cert(identity.chain(), identity.key())
            .map_err(io::Error::other)?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

/// The server name a sender sends. AirDrop peers have none, and receivers
/// don't check it.
pub fn server_name() -> ServerName<'static> {
    ServerName::try_from("airdrop.local").unwrap()
}

/// Accepts any server certificate, self-signed included (TLS-2).
#[derive(Debug)]
struct AnyServer(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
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

/// Offers client authentication without requiring it, and accepts any
/// certificate a client does present (TLS-3).
#[derive(Debug)]
struct AnyClient(WebPkiSupportedAlgorithms);

impl ClientCertVerifier for AnyClient {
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
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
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
