//! TLS towards the machines this crate connects to: an `https://` upstream proxy, and a
//! lookup service that is asked over `https://`.

use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{self, CertificateError, ClientConfig, RootCertStore};

/// Whose word is taken for who a TLS server is: the certificate authorities browsers
/// trust (Mozilla's list, which is built in and does not depend on the machine), and any
/// that were added to them.
#[derive(Clone)]
pub struct TlsTrust {
    connector: TlsConnector,
    /// How many authorities were added to the public ones.
    added: usize,
}

impl std::fmt::Debug for TlsTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsTrust")
            .field("added", &self.added)
            .finish_non_exhaustive()
    }
}

impl Default for TlsTrust {
    fn default() -> Self {
        Self::public()
    }
}

impl TlsTrust {
    /// The public authorities and no others.
    pub fn public() -> Self {
        static PUBLIC: OnceLock<TlsTrust> = OnceLock::new();
        PUBLIC
            .get_or_init(|| Self::build(Vec::new()).expect("the built-in authorities"))
            .clone()
    }

    /// The public authorities and those whose certificates are in `pem`: one or more
    /// `-----BEGIN CERTIFICATE-----` blocks. For a proxy whose certificate comes from an
    /// authority of one's own.
    pub fn with_authorities(pem: &[u8]) -> Result<Self, String> {
        let mut added = Vec::new();
        for certificate in CertificateDer::pem_slice_iter(pem) {
            added.push(certificate.map_err(|err| format!("it is not readable as PEM: {err}"))?);
        }
        if added.is_empty() {
            return Err("it holds no certificate (`-----BEGIN CERTIFICATE-----`)".to_string());
        }
        Self::build(added)
    }

    /// [`with_authorities`](Self::with_authorities), read from a file.
    pub fn with_authorities_in(file: &Path) -> Result<Self, String> {
        let pem = std::fs::read(file).map_err(|err| err.to_string())?;
        Self::with_authorities(&pem)
    }

    /// How many authorities were added to the public ones.
    pub fn added(&self) -> usize {
        self.added
    }

    fn build(added: Vec<CertificateDer<'static>>) -> Result<Self, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let count = added.len();
        for (at, certificate) in added.into_iter().enumerate() {
            roots.add(certificate).map_err(|err| {
                format!(
                    "certificate {} in it cannot be used as an authority: {err}",
                    at + 1
                )
            })?;
        }
        let mut config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("TLS cannot be set up: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        // What is spoken inside is HTTP/1.1, to a proxy and to a lookup service alike.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            connector: TlsConnector::from(Arc::new(config)),
            added: count,
        })
    }

    pub(crate) fn connector(&self) -> &TlsConnector {
        &self.connector
    }

    /// Starts TLS on a connection to the proxy `host`, and checks that it is that host.
    pub(crate) async fn connect_to_proxy(
        &self,
        host: &str,
        stream: TcpStream,
    ) -> Result<TlsStream<TcpStream>, TlsFailure> {
        // A host name, or an address written without brackets: a certificate can be
        // for either.
        let name = ServerName::try_from(host.to_string()).map_err(|_| TlsFailure {
            kind: "tls_certificate_error",
            what: "has a name no certificate can be for".to_string(),
        })?;
        self.connector
            .connect(name, stream)
            .await
            .map_err(|err| explain(&err))
    }
}

/// Why TLS could not be started with a proxy: what the proxy did, phrased to follow its
/// name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TlsFailure {
    /// Error type for the `Proxy-Status` header (RFC 9209).
    pub kind: &'static str,
    pub what: String,
}

fn explain(err: &io::Error) -> TlsFailure {
    let tls = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>());
    let Some(tls) = tls else {
        let what = if err.kind() == io::ErrorKind::UnexpectedEof {
            "closed the connection while TLS was being set up".to_string()
        } else {
            format!("broke off while TLS was being set up: {err}")
        };
        return TlsFailure {
            kind: "connection_terminated",
            what,
        };
    };
    match tls {
        rustls::Error::InvalidCertificate(reason) => TlsFailure {
            kind: "tls_certificate_error",
            what: format!("presented a certificate {}", fault_of(reason)),
        },
        // What came back is no TLS at all. The usual cause is a proxy that takes plain
        // HTTP on this port, which answers the handshake with an HTTP error.
        rustls::Error::InvalidMessage(_) => TlsFailure {
            kind: "tls_protocol_error",
            what: "did not answer in TLS (if it is a plain HTTP proxy, name it with `http://`)"
                .to_string(),
        },
        rustls::Error::AlertReceived(alert) => TlsFailure {
            kind: "tls_alert_received",
            what: format!("refused to set up TLS ({alert:?})"),
        },
        other => TlsFailure {
            kind: "tls_protocol_error",
            what: format!("could not be spoken to in TLS: {other}"),
        },
    }
}

/// What is wrong with a certificate, phrased to follow "presented a certificate".
fn fault_of(reason: &CertificateError) -> String {
    match reason {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            "that has expired".to_string()
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "that is not valid yet".to_string()
        }
        CertificateError::UnknownIssuer => {
            "from an authority that is not trusted (`--proxy-ca-file` names further ones)"
                .to_string()
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "that is for another name".to_string()
        }
        CertificateError::Revoked => "that was revoked".to_string(),
        // A certificate that is marked as an authority's and presented by a server as
        // its own: what a certificate signed with its own key is unless it was made to
        // say otherwise. The reason comes from a library that is not named here.
        other if format!("{other:?}").contains("CaUsedAsEndEntity") => {
            "that is an authority's own, not a server's".to_string()
        }
        other => format!("that cannot be accepted: {other:?}"),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Certificates made up for tests, and a TLS server to present them.

    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::rustls::{self, ServerConfig};

    use super::TlsTrust;

    /// A certificate authority of the test's own.
    pub(crate) struct Authority {
        issuer: Issuer<'static, KeyPair>,
        /// Its certificate, as the file a `--proxy-ca-file` names would hold it.
        pub pem: String,
    }

    /// When a certificate that is made is valid.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Validity {
        Now,
        Past,
        NotYet,
    }

    impl Authority {
        pub(crate) fn new(name: &str) -> Self {
            let key = KeyPair::generate().expect("a key");
            let mut params = CertificateParams::default();
            params.distinguished_name.push(DnType::CommonName, name);
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let pem = params.self_signed(&key).expect("a certificate").pem();
            Self {
                issuer: Issuer::new(params, key),
                pem,
            }
        }

        /// Those who trust this authority beside the public ones.
        pub(crate) fn trust(&self) -> TlsTrust {
            TlsTrust::with_authorities(self.pem.as_bytes()).expect("trust")
        }

        /// What makes a server the one called `names`, as far as this authority says.
        pub(crate) fn acceptor(&self, names: &[&str], validity: Validity) -> TlsAcceptor {
            let key = KeyPair::generate().expect("a key");
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            let mut params = CertificateParams::new(names).expect("names");
            let day = Duration::from_secs(24 * 3600);
            let now = SystemTime::now();
            let (from, until) = match validity {
                Validity::Now => (now - day, now + day),
                Validity::Past => (now - 3 * day, now - 2 * day),
                Validity::NotYet => (now + 2 * day, now + 3 * day),
            };
            params.not_before = from.into();
            params.not_after = until.into();
            let certificate = params.signed_by(&key, &self.issuer).expect("a certificate");
            acceptor_for(
                vec![certificate.der().clone()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
        }
    }

    /// A server that vouches for itself as `name`: its certificate is signed with its
    /// own key, and is marked as that of an authority or not. Returns the certificate
    /// as well, for those who are to take its word.
    pub(crate) fn self_signed(name: &str, as_authority: bool) -> (TlsAcceptor, String) {
        let key = KeyPair::generate().expect("a key");
        let mut params = CertificateParams::new(vec![name.to_string()]).expect("names");
        if as_authority {
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        }
        let certificate = params.self_signed(&key).expect("a certificate");
        let acceptor = acceptor_for(
            vec![certificate.der().clone()],
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
        );
        (acceptor, certificate.pem())
    }

    /// How a server ends a connection.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Goodbye {
        /// With the closing message of TLS.
        Said,
        /// By hanging up.
        Unsaid,
    }

    /// A server that speaks TLS the way `acceptor` has it, answers every connection
    /// with `answer` once it has read a request head, and reports each head it saw.
    pub(crate) async fn serve(
        acceptor: TlsAcceptor,
        answer: Vec<u8>,
        goodbye: Goodbye,
    ) -> (u16, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, answer, seen_tx) =
                    (acceptor.clone(), Arc::clone(&answer), seen_tx.clone());
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let _ = seen_tx.send(String::from_utf8_lossy(&head).into_owned());
                    let _ = stream.write_all(&answer).await;
                    let _ = stream.flush().await;
                    let _ = match goodbye {
                        Goodbye::Said => stream.shutdown().await,
                        // The connection under the TLS is closed, with nothing said
                        // inside it.
                        Goodbye::Unsaid => stream.get_mut().0.shutdown().await,
                    };
                    // Whatever else the client says is read before the connection goes:
                    // closing it on unread bytes would reset it, and take the answer
                    // along.
                    while matches!(stream.read(&mut chunk).await, Ok(n) if n > 0) {}
                });
            }
        });
        (port, seen_rx)
    }

    fn acceptor_for(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> TlsAcceptor {
        let config = ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("a certificate and its key");
        TlsAcceptor::from(Arc::new(config))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Authority;
    use super::*;

    #[test]
    fn authorities_are_read_from_pem() {
        assert_eq!(TlsTrust::public().added(), 0);
        let (one, other) = (Authority::new("one"), Authority::new("other"));
        assert_eq!(one.trust().added(), 1);
        // A file may hold several, with whatever else between them.
        let both = format!("# ours\n{}\nand theirs\n{}", one.pem, other.pem);
        assert_eq!(
            TlsTrust::with_authorities(both.as_bytes()).unwrap().added(),
            2
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, &one.pem).unwrap();
        assert_eq!(TlsTrust::with_authorities_in(&file).unwrap().added(), 1);
    }

    #[test]
    fn a_file_without_usable_authorities_is_refused_with_the_reason() {
        let refused = |pem: &str| TlsTrust::with_authorities(pem.as_bytes()).unwrap_err();
        assert!(refused("").contains("holds no certificate"));
        assert!(refused("just some text\n").contains("holds no certificate"));
        // A private key is not a certificate.
        let key = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert!(refused(key).contains("holds no certificate"));
        let cut_short = "-----BEGIN CERTIFICATE-----\nAAAA\n";
        assert!(
            refused(cut_short).contains("not readable as PEM"),
            "{}",
            refused(cut_short)
        );
        let not_one = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(
            refused(not_one).contains("certificate 1 in it cannot be used"),
            "{}",
            refused(not_one)
        );

        let missing = TlsTrust::with_authorities_in(Path::new("/nonexistent/ca.pem"));
        assert!(missing.is_err());
    }
}
