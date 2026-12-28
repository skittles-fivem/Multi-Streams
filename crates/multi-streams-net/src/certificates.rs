//! Whether a server is who it says. Windows judges, so certificates an administrator installed or
//! banned count, but without fetching anything: see [`crate::sys::certificates`].

use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use windows_sys::Win32::Foundation::{
    CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_INVALID_NAME, CERT_E_UNTRUSTEDROOT,
    CERT_E_WRONG_USAGE, CRYPT_E_REVOKED,
};

use crate::sys::certificates::{Shown, judge};

#[derive(Debug)]
pub struct Verifier {
    crypto: Arc<CryptoProvider>,
    /// Windows installs most of the roots it trusts only when it first meets them, from the
    /// network. This stands in for that: the roots Mozilla trusts, for servers Windows finds
    /// nothing wrong with but that it doesn't know who vouches for them.
    known: Arc<WebPkiServerVerifier>,
}

impl Verifier {
    pub fn new(crypto: Arc<CryptoProvider>) -> Result<Self, Error> {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
        Self::with_roots(crypto, roots)
    }

    fn with_roots(crypto: Arc<CryptoProvider>, roots: RootCertStore) -> Result<Self, Error> {
        let known = WebPkiServerVerifier::builder_with_provider(roots.into(), crypto.clone())
            .build()
            .map_err(|error| Error::General(error.to_string()))?;
        Ok(Self { crypto, known })
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        server: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let shown = Shown {
            certificate,
            others: others.iter().map(AsRef::as_ref).collect(),
            ocsp,
        };
        let name = server.to_str();
        // Windows takes "host." for another name than "host".
        let name = name.strip_suffix('.').unwrap_or(&name);
        let verdict = judge(&shown, name, now.as_secs())
            .map_err(|error| Error::General(error.to_string()))?;
        if verdict.code == 0 {
            return Ok(ServerCertVerified::assertion());
        }
        if verdict.only_unknown {
            return (self.known).verify_server_cert(certificate, others, server, ocsp, now);
        }
        Err(Error::InvalidCertificate(match verdict.code {
            CERT_E_CN_NO_MATCH | CERT_E_INVALID_NAME => CertificateError::NotValidForName,
            CRYPT_E_REVOKED => CertificateError::Revoked,
            CERT_E_EXPIRED => CertificateError::Expired,
            CERT_E_UNTRUSTEDROOT => CertificateError::UnknownIssuer,
            CERT_E_WRONG_USAGE => CertificateError::InvalidPurpose,
            code => {
                let error = std::io::Error::from_raw_os_error(code);
                CertificateError::Other(rustls::OtherError(Arc::new(error)))
            }
        }))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.crypto.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.crypto.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        (self.crypto.signature_verification_algorithms).supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::crypto;

    #[test]
    fn who_windows_does_not_know_yet_is_looked_for_among_the_known() {
        let server: CertificateDer<'_> = include_bytes!("../tests/certs/server.der")[..].into();
        let ask = |verifier: &Verifier, name: &'static str, at: UnixTime| {
            let name = ServerName::try_from(name).unwrap();
            let result = verifier.verify_server_cert(&server, &[], &name, &[], at);
            result.map(drop)
        };
        let real = Verifier::new(crypto()).unwrap();
        let unknown = Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        assert_eq!(ask(&real, "localhost", UnixTime::now()), unknown);

        let mut roots = RootCertStore::empty();
        let ca = include_bytes!("../tests/certs/ca.der");
        roots.add(ca[..].into()).unwrap();
        let knows = Verifier::with_roots(crypto(), roots).unwrap();
        assert_eq!(ask(&knows, "localhost", UnixTime::now()), Ok(()));
        assert!(ask(&knows, "other.test", UnixTime::now()).is_err());
        let long_ago = UnixTime::since_unix_epoch(std::time::Duration::from_secs(5));
        assert!(ask(&knows, "localhost", long_ago).is_err());
    }

    #[test]
    fn every_known_root_can_be_used() {
        let mut roots = RootCertStore::empty();
        let all = webpki_root_certs::TLS_SERVER_ROOT_CERTS;
        let (_, unusable) = roots.add_parsable_certificates(all.iter().cloned());
        assert!(all.len() > 100 && unusable == 0);
    }
}
