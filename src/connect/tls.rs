//! TLS, and what makes a certificate nobody issued trustworthy.
//!
//! In a LAN there is no certificate authority. A heat pump answers on
//! `https://EVSE1038.local` with a certificate it made itself, so during pairing the client
//! accepts it unverified, and the pairing token does the authenticating: it is mixed with
//! the certificate's fingerprint in the challenge response. `S2C §4. HTTPS Client checks
//! clientHmacChallengeResponse`: "if the challenge succeeds, the certificate fingerprint is
//! correct, and the certificate can be trusted. The client **must** pin the self-signed CA
//! (root) certificate, and trust this certificate for the remainder of the pairing
//! relation."
//!
//! [`TlsPolicy`] keeps the two situations apart: [`LanPairingOnly`](TlsPolicy::LanPairingOnly)
//! before the challenge, [`Pinned`](TlsPolicy::Pinned) ever after.
//!
//! The challenge binds the **leaf** certificate; what is pinned is the **CA** that signed
//! it (erratum E19), so the leaf can be renewed without pairing again.
//!
//! Everything here is TLS 1.3, the "Modern" level of the Dutch NCSC profile S2 Connect
//! refers to.

use alloc::string::{String, ToString as _};
use alloc::sync::Arc;
use std::sync::{Mutex, PoisonError};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme,
};

#[cfg(all(
    feature = "connect-server",
    any(feature = "tls-ring", feature = "tls-aws-lc-rs")
))]
mod ca;

#[cfg(all(
    feature = "connect-server",
    any(feature = "tls-ring", feature = "tls-aws-lc-rs")
))]
#[cfg_attr(
    docsrs,
    doc(cfg(all(
        feature = "connect-server",
        any(feature = "tls-ring", feature = "tls-aws-lc-rs")
    )))
)]
pub use ca::{LanCa, SelfSignedEndpoint};

pub use super::proto::Fingerprint;

/// The one protocol version spoken.
static VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// What a handshake revealed about a server that could not be authenticated yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturedIdentity {
    /// The leaf certificate, which the challenge response binds.
    pub leaf: Fingerprint,
    /// The topmost certificate presented, to pin once the challenge succeeds.
    ///
    /// Usually the self-signed CA. A server that sent its leaf alone gets that leaf pinned,
    /// and needs pairing again when it changes. It is taken from this handshake because the
    /// challenge vouches for nothing else (erratum E22).
    pub root: Fingerprint,
}

/// How a connection decides whether to trust the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsPolicy {
    /// The public PKI, through the platform's own trust store: for WAN endpoints.
    Web,
    /// Only a server whose certificate is this one, or is signed by it: for LAN endpoints
    /// after pairing.
    Pinned(Fingerprint),
    /// Any server, until the challenge response says which: for LAN **pairing** only.
    ///
    /// The first handshake decides the leaf certificate. A connection that presents another
    /// is refused, so what the challenge authenticated is what every later request reaches.
    LanPairingOnly,
}

impl super::proto::Peer {
    /// How to recognise this peer, for the session-initiation requests and the WebSocket.
    #[must_use]
    pub fn policy(&self) -> TlsPolicy {
        self.pin.map_or(TlsPolicy::Web, TlsPolicy::Pinned)
    }
}

impl TlsPolicy {
    /// Whether this policy authenticates the server.
    #[must_use]
    pub const fn authenticates(&self) -> bool {
        !matches!(self, TlsPolicy::LanPairingOnly)
    }
}

/// A `rustls` client configuration for one [`TlsPolicy`].
#[derive(Debug, Clone)]
pub struct TlsClient {
    config: Arc<rustls::ClientConfig>,
    lan: Option<Arc<LanVerifier>>,
}

impl TlsClient {
    /// Build a client configuration for a policy.
    ///
    /// Under [`TlsPolicy::LanPairingOnly`], build one for each pairing attempt: it accepts
    /// one server identity in its life.
    pub fn new(policy: &TlsPolicy) -> Result<Self, Error> {
        match policy {
            TlsPolicy::Web => {
                let verifier =
                    rustls_platform_verifier::Verifier::new(default_provider()?).map_err(tls)?;
                Self::with_verifier(Arc::new(verifier))
            }
            TlsPolicy::Pinned(pin) => Self::lan(Trust::Pinned(*pin)),
            TlsPolicy::LanPairingOnly => Self::lan(Trust::FirstSeen(Mutex::default())),
        }
    }

    /// For the LAN operations that never authenticate the server, `waitForPairing` and
    /// `preparePairing`, and so carry nothing secret.
    #[cfg(feature = "connect-client")]
    pub(crate) fn unauthenticated() -> Result<Self, Error> {
        Self::lan(Trust::Anyone)
    }

    fn lan(trust: Trust) -> Result<Self, Error> {
        let verifier = Arc::new(LanVerifier {
            trust,
            provider: default_provider()?,
        });
        Ok(Self {
            lan: Some(verifier.clone()),
            ..Self::with_verifier(verifier)?
        })
    }

    fn with_verifier(verifier: Arc<dyn ServerCertVerifier>) -> Result<Self, Error> {
        let config = rustls::ClientConfig::builder_with_provider(default_provider()?)
            .with_protocol_versions(VERSIONS)
            .map_err(tls)?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(Self {
            config: Arc::new(config),
            lan: None,
        })
    }

    /// The configuration, to hand to `reqwest` or `tokio-rustls`.
    #[must_use]
    pub fn config(&self) -> Arc<rustls::ClientConfig> {
        self.config.clone()
    }

    /// The server every request has reached, under [`TlsPolicy::LanPairingOnly`] and once
    /// there has been a handshake.
    #[must_use]
    pub fn captured(&self) -> Option<CapturedIdentity> {
        match &self.lan.as_ref()?.trust {
            Trust::FirstSeen(seen) => *seen.lock().unwrap_or_else(PoisonError::into_inner),
            Trust::Pinned(_) | Trust::Anyone => None,
        }
    }
}

#[derive(Debug)]
enum Trust {
    Pinned(Fingerprint),
    FirstSeen(Mutex<Option<CapturedIdentity>>),
    #[cfg_attr(not(feature = "connect-client"), allow(dead_code))]
    Anyone,
}

#[derive(Debug)]
struct LanVerifier {
    trust: Trust,
    provider: Arc<CryptoProvider>,
}

impl LanVerifier {
    /// Check names, validity and signatures with `anchor` as the only trust anchor.
    fn verify_against(
        &self,
        anchor: &CertificateDer<'_>,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let mut roots = RootCertStore::empty();
        roots.add(anchor.clone().into_owned())?;
        let verdict =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
                .build()
                .map_err(|e| TlsError::General(e.to_string()))?
                .verify_server_cert(leaf, intermediates, server_name, ocsp_response, now);
        match verdict {
            // A leaf that is its own anchor may be marked as a CA, or be signed by a CA the
            // server did not send. There is no chain to verify then, only the name.
            Err(TlsError::InvalidCertificate(
                CertificateError::UnknownIssuer | CertificateError::Other(_),
            )) if anchor == leaf => {
                rustls::client::verify_server_name(&ParsedCertificate::try_from(leaf)?, server_name)
                    .map(|()| ServerCertVerified::assertion())
            }
            verdict => verdict,
        }
    }
}

impl ServerCertVerifier for LanVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let verify = |anchor| {
            self.verify_against(anchor, leaf, intermediates, server_name, ocsp_response, now)
        };
        match &self.trust {
            Trust::Anyone => Ok(ServerCertVerified::assertion()),
            Trust::Pinned(pin) => {
                let anchor = core::iter::once(leaf)
                    .chain(intermediates)
                    .find(|cert| Fingerprint::of(cert) == *pin)
                    .ok_or(CertificateError::UnknownIssuer)?;
                verify(anchor)
            }
            // `S2C §Certificate validation`: "With the exemption of some cases where the
            // authenticity cannot be verified yet, all checks must be performed".
            Trust::FirstSeen(seen) => {
                let root = intermediates.last().unwrap_or(leaf);
                let verified = verify(root)?;
                let presented = CapturedIdentity {
                    leaf: Fingerprint::of(leaf),
                    root: Fingerprint::of(root),
                };
                let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
                if seen.get_or_insert(presented).leaf != presented.leaf {
                    return Err(CertificateError::ApplicationVerificationFailure.into());
                }
                Ok(verified)
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not spoken".to_string()))
    }

    /// Never skipped: the server must hold the key of the certificate it presents, or the
    /// fingerprint in the challenge response would prove nothing.
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The process's crypto provider, installing the bundled one if the application has not
/// installed its own.
pub fn default_provider() -> Result<Arc<CryptoProvider>, Error> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Ok(provider.clone());
    }

    #[cfg(feature = "tls-aws-lc-rs")]
    let bundled = Some(rustls::crypto::aws_lc_rs::default_provider());
    // Deprecated from rustls 0.23.48 for want of post-quantum key exchange; it is the
    // provider for targets that cannot build aws-lc.
    #[cfg(all(feature = "tls-ring", not(feature = "tls-aws-lc-rs")))]
    #[allow(deprecated)]
    let bundled = Some(rustls::crypto::ring::default_provider());
    #[cfg(not(any(feature = "tls-ring", feature = "tls-aws-lc-rs")))]
    let bundled: Option<CryptoProvider> = None;

    let Some(provider) = bundled else {
        return Err(Error::Tls(
            "no TLS crypto provider: build with the `tls-aws-lc-rs` or `tls-ring` feature, \
             or install one yourself with rustls::crypto::CryptoProvider::install_default"
                .to_string(),
        ));
    };
    // Losing a race with another thread is fine: read back whichever won.
    let _ = provider.install_default();
    CryptoProvider::get_default()
        .cloned()
        .ok_or_else(|| Error::Tls("no crypto provider could be installed".to_string()))
}

/// A server configuration for a certificate chain, leaf first, and the leaf's private key.
///
/// For a WAN endpoint. A LAN endpoint gets one from [`SelfSignedEndpoint::server_config`].
#[cfg(feature = "connect-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "connect-server")))]
pub fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
) -> Result<Arc<rustls::ServerConfig>, Error> {
    let config = rustls::ServerConfig::builder_with_provider(default_provider()?)
        .with_protocol_versions(VERSIONS)
        .map_err(tls)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(tls)?;
    Ok(Arc::new(config))
}

/// Something went wrong setting up TLS.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A certificate, a key or the configuration was refused, or there is no provider.
    #[error("TLS: {0}")]
    Tls(String),
}

#[allow(clippy::needless_pass_by_value)]
fn tls(error: impl core::fmt::Display) -> Error {
    Error::Tls(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "tls-ring", feature = "tls-aws-lc-rs"))]
    #[test]
    fn a_bundled_provider_is_installed_once_and_read_back() {
        let first = default_provider().unwrap();
        assert!(Arc::ptr_eq(&first, &default_provider().unwrap()));
        assert!(CryptoProvider::get_default().is_some());
        for policy in [TlsPolicy::Web, TlsPolicy::LanPairingOnly] {
            assert!(TlsClient::new(&policy).unwrap().captured().is_none());
        }
    }

    /// Without a provider every policy fails with a message, not a panic inside `rustls`.
    #[cfg(not(any(feature = "tls-ring", feature = "tls-aws-lc-rs")))]
    #[test]
    fn with_no_provider_every_policy_fails_the_same_readable_way() {
        for policy in [TlsPolicy::Web, TlsPolicy::LanPairingOnly] {
            let Err(Error::Tls(message)) = TlsClient::new(&policy) else {
                panic!("there is no provider to build with");
            };
            assert!(message.contains("tls-aws-lc-rs"), "{message}");
            assert!(message.contains("install_default"), "{message}");
        }
    }
}
