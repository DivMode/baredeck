//! The console's certificate, pinned by its SHA-256 fingerprint.
//!
//! UniFi consoles present a self-signed certificate that names `unifi.local`
//! rather than the address they are reached at, so neither the chain nor the
//! name can be checked. Verification is never turned off: the leaf must have
//! the pinned fingerprint, and the handshake's signatures are still checked
//! with the leaf's key. With no pin set, the first leaf seen is trusted and
//! pinned (trust on first use); the caller saves it.

use std::{
    fmt,
    str::FromStr,
    sync::{Arc, Mutex, PoisonError},
};

use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};

/// A certificate's SHA-256 fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn of(der: &[u8]) -> Self {
        Self(Sha256::digest(der).into())
    }
}

/// Upper-case hex pairs joined by colons, as browsers show it.
impl fmt::Display for Fingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(":")?;
            }
            write!(formatter, "{byte:02X}")?;
        }
        Ok(())
    }
}

/// 64 hex digits, in either case, with or without colons or spaces between
/// them.
impl FromStr for Fingerprint {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let digits: Vec<u32> = text
            .chars()
            .filter(|ch| !matches!(ch, ':' | ' '))
            .map(|ch| ch.to_digit(16).ok_or(()))
            .collect::<Result<_, _>>()?;
        if digits.len() != 64 {
            return Err(());
        }
        let mut bytes = [0; 32];
        for (byte, pair) in bytes.iter_mut().zip(digits.chunks(2)) {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "two hex digits make at most 255"
            )]
            let value = (pair[0] * 16 + pair[1]) as u8;
            *byte = value;
        }
        Ok(Self(bytes))
    }
}

/// The pinned fingerprint, shared by the verifier and the client that reads
/// what happened in the handshake.
#[derive(Debug, Default)]
pub struct Pin(Mutex<PinState>);

#[derive(Debug, Default)]
struct PinState {
    pinned: Option<Fingerprint>,
    /// A leaf trusted on first use, until the caller takes it to save it.
    learned: Option<Fingerprint>,
    /// The last leaf refused, until the caller takes it.
    refused: Option<Fingerprint>,
}

/// A leaf the pin refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub seen: Fingerprint,
    pub pinned: Fingerprint,
}

impl Pin {
    pub fn new(pinned: Option<Fingerprint>) -> Self {
        Self(Mutex::new(PinState {
            pinned,
            ..PinState::default()
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PinState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `seen` may be trusted; with no pin, it becomes the pin.
    fn check(&self, seen: Fingerprint) -> bool {
        let mut state = self.state();
        match state.pinned {
            Some(pinned) if pinned == seen => true,
            Some(_) => {
                state.refused = Some(seen);
                false
            }
            None => {
                state.pinned = Some(seen);
                state.learned = Some(seen);
                true
            }
        }
    }

    /// The leaf trusted on first use since this was last asked.
    pub fn take_learned(&self) -> Option<Fingerprint> {
        self.state().learned.take()
    }

    /// The leaf refused since this was last asked, and the pin it failed.
    pub fn take_refused(&self) -> Option<Refused> {
        let mut state = self.state();
        let seen = state.refused.take()?;
        state.pinned.map(|pinned| Refused { seen, pinned })
    }
}

/// A TLS client configuration that trusts only the pinned leaf.
pub fn client_config(pin: Arc<Pin>) -> Result<ClientConfig, Error> {
    #[expect(
        deprecated,
        reason = "ring builds with no C toolchain beyond the one already used, and is what the \
                  rest of the tree uses; it lacks post-quantum key exchange, which a pinned \
                  console on the local network does not need"
    )]
    let provider = Arc::new(ring::default_provider());
    Ok(ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
        .with_no_client_auth())
}

#[derive(Debug)]
struct Pinned {
    pin: Arc<Pin>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if self.pin.check(Fingerprint::of(end_entity)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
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
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Certified;

    use anyhow::Result;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsConnector;

    #[test]
    fn fingerprints_read_as_people_copy_them() {
        let colons = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";
        let parsed: Fingerprint = colons.parse().expect("colon-separated");
        assert_eq!(parsed.to_string(), colons);
        let bare: Fingerprint = colons
            .replace(':', "")
            .to_lowercase()
            .parse()
            .expect("bare lower-case hex");
        assert_eq!(bare, parsed);
        assert!("AB:CD".parse::<Fingerprint>().is_err());
        assert!(colons.replace('A', "G").parse::<Fingerprint>().is_err());
    }

    /// A real handshake with `pin` against a listener serving `served`.
    async fn handshake(pin: &Arc<Pin>, served: &Certified) -> Result<bool> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let acceptor = served.acceptor()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            // The server's side fails when the client refuses it.
            let _accepted = acceptor.accept(stream).await;
            anyhow::Ok(())
        });
        let connector = TlsConnector::from(Arc::new(client_config(Arc::clone(pin))?));
        let stream = TcpStream::connect(address).await?;
        // The certificate names unifi.local, not the address.
        let name = ServerName::try_from("192.168.1.1")?;
        let connected = connector.connect(name, stream).await.is_ok();
        server.await??;
        Ok(connected)
    }

    #[tokio::test]
    async fn the_first_leaf_is_pinned_and_another_is_then_refused() -> Result<()> {
        let first = Certified::new()?;
        let pin = Arc::new(Pin::default());
        assert!(handshake(&pin, &first).await?);
        assert_eq!(pin.take_learned(), Some(first.fingerprint()));
        assert_eq!(pin.take_learned(), None, "learned once");

        // The same console again.
        assert!(handshake(&pin, &first).await?);
        assert_eq!(pin.take_refused(), None);

        let other = Certified::new()?;
        assert!(!handshake(&pin, &other).await?);
        assert_eq!(
            pin.take_refused(),
            Some(Refused {
                seen: other.fingerprint(),
                pinned: first.fingerprint(),
            })
        );
        assert_eq!(pin.take_learned(), None);
        Ok(())
    }

    #[tokio::test]
    async fn a_set_pin_accepts_only_its_leaf() -> Result<()> {
        let console = Certified::new()?;
        let pin = Arc::new(Pin::new(Some(console.fingerprint())));
        assert!(handshake(&pin, &console).await?);
        assert_eq!(pin.take_learned(), None, "a set pin is never replaced");

        let stranger = Certified::new()?;
        let pin = Arc::new(Pin::new(Some(stranger.fingerprint())));
        assert!(!handshake(&pin, &console).await?);
        assert_eq!(
            pin.take_refused().map(|refused| refused.seen),
            Some(console.fingerprint())
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_handshake_signature_is_still_checked() -> Result<()> {
        // A server that presents the console's certificate without its key
        // (signing with another) must fail, though the leaf matches the pin.
        let console = Certified::new()?;
        let impostor = console.with_key_of(&Certified::new()?);
        let pin = Arc::new(Pin::new(Some(console.fingerprint())));
        assert!(!handshake(&pin, &impostor).await?);
        Ok(())
    }
}
