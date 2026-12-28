//! The certificates of a LAN endpoint, which nobody else can issue.

use alloc::string::{String, ToString as _};
use alloc::sync::Arc;
use alloc::vec::Vec;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use super::{Error, Fingerprint, server_config, tls};

/// The certificate authority of one LAN endpoint, which paired clients pin.
///
/// Make one when the device is first started, store [`to_pem`](Self::to_pem), and load it
/// ever after: clients that pinned it cannot connect to an endpoint with another, and
/// would have to be paired again.
///
/// ```
/// # #[cfg(any(feature = "tls-ring", feature = "tls-aws-lc-rs"))] {
/// use s2_kit::connect::tls::LanCa;
///
/// # let load = || None::<String>;
/// # let store = |_: &str| ();
/// let ca = match load() {
///     Some(pem) => LanCa::from_pem(&pem)?,
///     None => {
///         let ca = LanCa::generate()?;
///         store(&ca.to_pem());
///         ca
///     }
/// };
/// // A new leaf at every start is fine: it is signed by the same CA.
/// let endpoint = ca.issue(["evse1038.local"])?;
/// # let _ = endpoint; }
/// # Ok::<(), s2_kit::connect::tls::Error>(())
/// ```
pub struct LanCa {
    certificate: CertificateDer<'static>,
    certificate_pem: String,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
}

/// A leaf certificate signed by a [`LanCa`]: what a LAN endpoint serves HTTPS with.
#[derive(Debug)]
pub struct SelfSignedEndpoint {
    /// The chain to serve: the leaf, then the CA.
    pub chain: Vec<CertificateDer<'static>>,
    /// The leaf's private key.
    pub key: PrivateKeyDer<'static>,
    /// The leaf's fingerprint, which the challenge response binds.
    pub leaf: Fingerprint,
    /// The CA's fingerprint, which clients pin.
    pub ca: Fingerprint,
}

impl LanCa {
    /// Make a new authority.
    pub fn generate() -> Result<Self, Error> {
        let key = rcgen::KeyPair::generate().map_err(tls)?;
        let certificate = Self::params().self_signed(&key).map_err(tls)?;
        Ok(Self {
            certificate: certificate.der().clone(),
            certificate_pem: certificate.pem(),
            issuer: rcgen::Issuer::new(Self::params(), key),
        })
    }

    /// Load what [`to_pem`](Self::to_pem) wrote.
    pub fn from_pem(pem: &str) -> Result<Self, Error> {
        use rustls::pki_types::{PrivatePkcs8KeyDer, pem::PemObject as _};

        let certificate = CertificateDer::from_pem_slice(pem.as_bytes()).map_err(tls)?;
        let key = PrivatePkcs8KeyDer::from_pem_slice(pem.as_bytes()).map_err(tls)?;
        let key = rcgen::KeyPair::try_from(&key).map_err(tls)?;
        // A certificate carries its public key, so one that does not contain ours is
        // another authority's.
        let public = key.public_key_raw();
        if !certificate.windows(public.len()).any(|w| w == public) {
            return Err(Error::Tls(
                "the CA certificate does not belong to the key".to_string(),
            ));
        }
        let certificate_pem = pem
            .split_inclusive("-----END CERTIFICATE-----")
            .next()
            .unwrap_or(pem)
            .to_string()
            + "\n";
        Ok(Self {
            certificate,
            certificate_pem,
            issuer: rcgen::Issuer::new(Self::params(), key),
        })
    }

    /// The certificate and its **private key**, to store where only this device can read.
    #[must_use]
    pub fn to_pem(&self) -> String {
        alloc::format!(
            "{}{}",
            self.certificate_pem,
            self.issuer.key().serialize_pem()
        )
        // The PEM encoder writes `\r\n` on Windows.
        .replace("\r\n", "\n")
    }

    /// The fingerprint clients pin.
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.certificate)
    }

    /// Issue a certificate for every name and IP address clients reach the endpoint by.
    pub fn issue(
        &self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<SelfSignedEndpoint, Error> {
        let names: Vec<String> = names.into_iter().map(Into::into).collect();
        let Some(primary) = names.first().cloned() else {
            return Err(Error::Tls(
                "a certificate needs at least one name".to_string(),
            ));
        };
        // This sorts the names from the addresses.
        let mut params = rcgen::CertificateParams::new(names).map_err(tls)?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, primary);
        let key = rcgen::KeyPair::generate().map_err(tls)?;
        let leaf = params.signed_by(&key, &self.issuer).map_err(tls)?;
        Ok(SelfSignedEndpoint {
            leaf: Fingerprint::of(leaf.der()),
            ca: self.fingerprint(),
            chain: alloc::vec![leaf.der().clone(), self.certificate.clone()],
            key: PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        })
    }

    /// Constant, because the issuer named in a leaf must equal the subject of the stored
    /// certificate after a restart. The key tells one authority from another.
    fn params() -> rcgen::CertificateParams {
        use rcgen::{BasicConstraints, DnType, IsCa, KeyUsagePurpose};

        let mut params = rcgen::CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = alloc::vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "s2-kit LAN endpoint CA");
        params
    }
}

impl core::fmt::Debug for LanCa {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "LanCa({})", self.fingerprint())
    }
}

impl SelfSignedEndpoint {
    /// A server configuration serving this chain.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, Error> {
        server_config(self.chain.clone(), self.key.clone_key())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    fn verify(
        verifier: &LanVerifier,
        chain: &[CertificateDer<'static>],
        name: &str,
        at: u64,
    ) -> Result<(), TlsError> {
        let (leaf, rest) = chain.split_first().unwrap();
        verifier
            .verify_server_cert(
                leaf,
                rest,
                &ServerName::try_from(name.to_string()).unwrap(),
                &[],
                UnixTime::since_unix_epoch(core::time::Duration::from_secs(at)),
            )
            .map(drop)
    }

    fn lan(trust: Trust) -> LanVerifier {
        LanVerifier {
            trust,
            provider: default_provider().unwrap(),
        }
    }

    fn first_seen() -> LanVerifier {
        lan(Trust::FirstSeen(Mutex::default()))
    }

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn a_second_identity_is_refused_and_the_first_kept() {
        let ca = LanCa::generate().unwrap();
        let genuine = ca.issue(["evse.local"]).unwrap();
        let other = ca.issue(["evse.local"]).unwrap();
        let client = TlsClient::lan(Trust::FirstSeen(Mutex::default())).unwrap();
        let verifier = client.lan.as_deref().unwrap();
        verify(verifier, &genuine.chain, "evse.local", NOW).unwrap();
        verify(verifier, &genuine.chain, "evse.local", NOW).unwrap();
        assert!(verify(verifier, &other.chain, "evse.local", NOW).is_err());
        assert_eq!(
            client.captured(),
            Some(CapturedIdentity {
                leaf: genuine.leaf,
                root: ca.fingerprint(),
            })
        );
    }

    #[test]
    fn names_and_validity_are_checked_before_the_server_is_known() {
        let ca = LanCa::generate().unwrap();
        let endpoint = ca.issue(["evse.local", "127.0.0.1"]).unwrap();
        let alone = &endpoint.chain[..1];
        for chain in [&endpoint.chain[..], alone] {
            assert!(verify(&first_seen(), chain, "evse.local", NOW).is_ok());
            assert!(verify(&first_seen(), chain, "127.0.0.1", NOW).is_ok());
            assert!(verify(&first_seen(), chain, "other.local", NOW).is_err());
            assert!(verify(&first_seen(), chain, "evse.local", 0).is_err());
        }
        // A chain that does not hold together.
        let stranger = LanCa::generate().unwrap();
        let spliced = [endpoint.chain[0].clone(), stranger.certificate.clone()];
        assert!(verify(&first_seen(), &spliced, "evse.local", NOW).is_err());
    }

    #[test]
    fn a_pinned_ca_outlives_its_leaf_and_a_restart() {
        let ca = LanCa::generate().unwrap();
        let pinned = lan(Trust::Pinned(ca.fingerprint()));
        let restarted = LanCa::from_pem(&ca.to_pem()).unwrap();
        assert_eq!(restarted.fingerprint(), ca.fingerprint());
        assert_eq!(restarted.to_pem(), ca.to_pem());
        let crlf = ca.to_pem().replace('\n', "\r\n");
        assert_eq!(LanCa::from_pem(&crlf).unwrap().to_pem(), ca.to_pem());
        let renewed = restarted.issue(["evse.local"]).unwrap();
        assert!(verify(&pinned, &renewed.chain, "evse.local", NOW).is_ok());
        assert!(verify(&pinned, &renewed.chain, "other.local", NOW).is_err());

        let stranger = LanCa::generate().unwrap().issue(["evse.local"]).unwrap();
        assert!(verify(&pinned, &stranger.chain, "evse.local", NOW).is_err());

        let leaf = lan(Trust::Pinned(renewed.leaf));
        assert!(verify(&leaf, &renewed.chain[..1], "evse.local", NOW).is_ok());
        assert!(verify(&leaf, &renewed.chain[..1], "other.local", NOW).is_err());
    }

    #[test]
    fn a_ca_is_refused_with_somebody_elses_key_or_without_one() {
        let (one, two) = (LanCa::generate().unwrap(), LanCa::generate().unwrap());
        let mixed = one.certificate_pem.clone() + &two.issuer.key().serialize_pem();
        assert!(LanCa::from_pem(&mixed).is_err());
        assert!(LanCa::from_pem(&one.certificate_pem).is_err());
        assert!(!alloc::format!("{one:?}").contains("PRIVATE"));
    }

    #[test]
    fn a_certificate_needs_a_name() {
        let ca = LanCa::generate().unwrap();
        assert!(ca.issue(Vec::<String>::new()).is_err());
    }
}
