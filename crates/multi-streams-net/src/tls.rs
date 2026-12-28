//! TLS: the ring library, Windows' judgement of certificates, and nobody's leave to skip it.

use std::io;
use std::sync::Arc;

use multi_streams_types::error::{Error, ErrorKind};
use rustls::ClientConfig;
use rustls::client::Resumption;
use rustls::crypto::{CryptoProvider, ring};
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use crate::certificates::Verifier;
use crate::{Alpn, NetError, Stream, TlsRequest};

const HTTP_1_1: &[u8] = b"http/1.1";

/// The one place that picks the library that encrypts.
///
/// rustls deprecated this one in 0.23.48, as ring has no key exchange that would hold against a
/// quantum computer. The other choice, aws-lc-rs, needs more tools to build.
#[allow(deprecated)]
pub fn crypto() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// The setups in use. They share the way certificates are checked, and nothing else.
pub struct Tls {
    http: Arc<ClientConfig>,
    /// Offers no protocol: for proxies, and for what isn't HTTP.
    other: Arc<ClientConfig>,
}

impl Tls {
    /// Certificates are checked by Windows, so those an administrator installed are trusted.
    pub fn system() -> Result<Self, NetError> {
        let failed = |error: rustls::Error| NetError::Tls(error.to_string());
        let verifier = Verifier::new(crypto()).map_err(failed)?;
        let config = ClientConfig::builder_with_provider(crypto())
            .with_safe_default_protocol_versions()
            .map_err(failed)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        Ok(Self::new(config))
    }

    pub fn new(config: ClientConfig) -> Self {
        let with = |protocols: &[&[u8]]| {
            let mut config = config.clone();
            config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
            // A clone would share the sessions.
            config.resumption = Resumption::in_memory_sessions(256);
            Arc::new(config)
        };
        Self {
            http: with(&[HTTP_1_1]),
            other: with(&[]),
        }
    }

    /// Fails for a name no certificate can be for, before anything is connected.
    pub fn prepare(&self, request: TlsRequest<'_>) -> Result<Handshake, NetError> {
        let name = ServerName::try_from(request.name.to_owned())
            .map_err(|_| NetError::Tls(format!("{} can’t have a certificate", request.name)))?;
        let base = match request.alpn {
            Alpn::Http11 => &self.http,
            Alpn::None => &self.other,
        };
        let config = match request.sessions {
            None => base.clone(),
            Some(sessions) => {
                let mut config = ClientConfig::clone(base);
                config.resumption = Resumption::store(sessions.store());
                Arc::new(config)
            }
        };
        Ok(Handshake { config, name })
    }

    /// With a proxy itself, not with what is behind it.
    pub fn prepare_proxy(&self, host: &str) -> Result<Handshake, NetError> {
        self.prepare(TlsRequest {
            name: host,
            alpn: Alpn::None,
            sessions: None,
        })
    }
}

#[derive(Clone)]
pub struct Handshake {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
}

impl Handshake {
    pub async fn run(self, stream: Box<dyn Stream>) -> Result<Box<dyn Stream>, NetError> {
        let offered = self.config.alpn_protocols.clone();
        let host = self.name.to_str().into_owned();
        let stream = TlsConnector::from(self.config)
            .connect(self.name, stream)
            .await
            .map_err(|error| failure(&host, &error))?;
        // A server may leave it open, but not pick something else.
        match stream.get_ref().1.alpn_protocol() {
            Some(chosen) if !offered.iter().any(|name| name == chosen) => {
                let chosen = String::from_utf8_lossy(chosen);
                Err(NetError::Tls(format!(
                    "{host} chose {}, which was not offered",
                    chosen.escape_debug()
                )))
            }
            _ => Ok(Box::new(stream)),
        }
    }
}

fn failure(host: &str, error: &io::Error) -> NetError {
    let inner = error.get_ref().and_then(|inner| inner.downcast_ref());
    match inner {
        Some(rustls::Error::InvalidCertificate(_)) => {
            NetError::Certificate(format!("{host}: {error}"))
        }
        Some(_) => NetError::Tls(format!("{host}: {error}")),
        None => {
            let kind = match Error::from_connection(error).kind() {
                // Some servers just hang up on what they don't like.
                ErrorKind::Connection => return NetError::Tls(format!("{host}: {error}")),
                kind => kind,
            };
            NetError::Connect(Error::new(kind, format!("{host}, starting TLS: {error}")))
        }
    }
}

/// Only in tests: a server's side with the certificate in `tests/certs`, and a client's that trusts
/// nothing but what signed it.
#[cfg(test)]
pub mod for_tests {
    use super::*;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use rustls::{RootCertStore, ServerConfig};
    use tokio_rustls::TlsAcceptor;

    pub fn acceptor(protocols: &[&[u8]]) -> TlsAcceptor {
        let certificate = include_bytes!("../tests/certs/server.der").to_vec().into();
        let key = include_bytes!("../tests/certs/server-key.der").to_vec();
        let mut config = ServerConfig::builder_with_provider(crypto())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], PrivatePkcs8KeyDer::from(key).into())
            .unwrap();
        config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
        Arc::new(config).into()
    }

    pub fn client() -> Tls {
        let mut roots = RootCertStore::empty();
        let ca = include_bytes!("../tests/certs/ca.der").to_vec();
        roots.add(ca.into()).unwrap();
        let config = ClientConfig::builder_with_provider(crypto())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Tls::new(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TlsSessions;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio_rustls::TlsAcceptor;

    /// What both sides made of one handshake: the client's result, and at the server the name asked
    /// for, the protocol agreed on, and whether it went on from an earlier session.
    async fn shake(
        client: &Tls,
        acceptor: &TlsAcceptor,
        request: TlsRequest<'_>,
    ) -> (Result<(), NetError>, Option<Seen>) {
        let (near, far) = duplex(64 * 1024);
        let server = async {
            let mut stream = acceptor.accept(far).await.ok()?;
            stream.write_all(b"x").await.ok()?;
            stream.flush().await.ok()?;
            let session = stream.get_ref().1;
            Some(Seen {
                name: session.server_name().map(str::to_owned),
                protocol: session.alpn_protocol().map(<[u8]>::to_vec),
                resumed: session.handshake_kind() == Some(rustls::HandshakeKind::Resumed),
            })
        };
        let client = async {
            let mut stream = client.prepare(request)?.run(Box::new(near)).await?;
            // The tickets come with the first bytes.
            assert_eq!(stream.read_u8().await.unwrap(), b'x');
            Ok(())
        };
        tokio::join!(client, server)
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Seen {
        name: Option<String>,
        protocol: Option<Vec<u8>>,
        resumed: bool,
    }

    fn plain(name: &str) -> TlsRequest<'_> {
        TlsRequest {
            name,
            alpn: Alpn::None,
            sessions: None,
        }
    }

    #[tokio::test]
    async fn only_http_1_1_is_ever_spoken_and_an_address_is_not_named() {
        let both = for_tests::acceptor(&[b"h2", b"http/1.1"]);
        let (done, seen) = shake(&for_tests::client(), &both, TlsRequest::http("localhost")).await;
        assert_eq!(done, Ok(()));
        let seen = seen.unwrap();
        assert_eq!(seen.name.as_deref(), Some("localhost"));
        assert_eq!(seen.protocol.as_deref(), Some(HTTP_1_1));

        let client = for_tests::client();
        let (done, seen) = shake(&client, &both, TlsRequest::http("127.0.0.1")).await;
        assert_eq!((done, seen.unwrap().name), (Ok(()), None));
        let (done, seen) = shake(&client, &both, plain("localhost")).await;
        assert_eq!((done, seen.unwrap().protocol), (Ok(()), None));
        // A server that knows nothing of protocols is fine; one that has only HTTP/2 is not.
        let none = for_tests::acceptor(&[]);
        assert_eq!(
            shake(&client, &none, TlsRequest::http("localhost")).await.0,
            Ok(())
        );
        let h2 = for_tests::acceptor(&[b"h2"]);
        let (done, _) = shake(&client, &h2, TlsRequest::http("localhost")).await;
        assert!(matches!(done, Err(NetError::Tls(_))), "{done:?}");
    }

    #[tokio::test]
    async fn a_certificate_must_be_trusted_and_for_that_name() {
        let server = for_tests::acceptor(&[]);
        let client = for_tests::client();
        let (done, _) = shake(&client, &server, TlsRequest::http("other.test")).await;
        assert!(matches!(done, Err(NetError::Certificate(_))), "{done:?}");
        // Windows has never heard of who signed it.
        let (done, _) = shake(&Tls::system().unwrap(), &server, plain("localhost")).await;
        assert!(matches!(done, Err(NetError::Certificate(_))), "{done:?}");
        let done = client.prepare(plain("a b")).err();
        assert!(matches!(done, Some(NetError::Tls(_))), "{done:?}");
    }

    #[tokio::test]
    async fn sessions_go_on_only_within_their_own_store() {
        let server = for_tests::acceptor(&[]);
        let client = for_tests::client();
        let resumed = async |request| shake(&client, &server, request).await.1.unwrap().resumed;
        assert!(!resumed(plain("localhost")).await);
        assert!(resumed(plain("localhost")).await);
        assert!(!resumed(TlsRequest::http("localhost")).await);

        let (one, two) = (TlsSessions::default(), TlsSessions::default());
        let own = |sessions| TlsRequest {
            sessions: Some(sessions),
            ..plain("localhost")
        };
        assert!(!resumed(own(&one)).await);
        assert!(resumed(own(&one)).await);
        assert!(!resumed(own(&two)).await);
    }

    #[tokio::test]
    async fn a_server_that_hangs_up_is_a_broken_connection() {
        let (near, far) = duplex(1024);
        drop(far);
        let handshake = for_tests::client().prepare(plain("localhost")).unwrap();
        let error = handshake.run(Box::new(near)).await.err().unwrap();
        assert!(matches!(error, NetError::Connect(_)), "{error:?}");
        assert_eq!(Error::from(error).kind(), ErrorKind::ConnectionInterrupted);
    }
}
