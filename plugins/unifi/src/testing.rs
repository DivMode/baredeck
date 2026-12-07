//! A self-signed certificate like a UniFi console's, and a TLS listener
//! configuration that serves it, for the tests.

use std::sync::Arc;

use anyhow::Result;
use rustls::{
    ServerConfig,
    crypto::ring,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use tokio_rustls::TlsAcceptor;

use crate::tls::Fingerprint;

pub struct Certified {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Certified {
    /// A new certificate naming `unifi.local`, as consoles' do.
    pub fn new() -> Result<Self> {
        let made = rcgen::generate_simple_self_signed(vec!["unifi.local".to_owned()])?;
        Ok(Self {
            cert: made.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()).into(),
        })
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.cert)
    }

    /// This certificate with `other`'s private key, which does not match it.
    pub fn with_key_of(&self, other: &Self) -> Self {
        Self {
            cert: self.cert.clone(),
            key: other.key.clone_key(),
        }
    }

    pub fn acceptor(&self) -> Result<TlsAcceptor> {
        #[expect(deprecated, reason = "the same provider as the client's (tls.rs)")]
        let provider = Arc::new(ring::default_provider());
        let key = provider
            .key_provider
            .load_private_key(self.key.clone_key())?;
        // Not `with_single_cert`, which refuses a key that does not match.
        let served = Arc::new(CertifiedKey::new(vec![self.cert.clone()], key));
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Always(served)));
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

#[derive(Debug)]
struct Always(Arc<CertifiedKey>);

impl ResolvesServerCert for Always {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}
