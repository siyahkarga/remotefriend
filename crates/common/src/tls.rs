//! TLS helpers: fingerprint-pinned client + server acceptor.
//! Security model: the client pins the full certificate SHA-256 fingerprint and
//! verifies the TLS handshake signature with rustls. Pinning replaces name/CA validation.

use anyhow::{Context, Result};
use std::sync::Arc;

/// Explicitly install the rustls crypto provider (ring). Every binary that uses TLS
/// must call this once at startup (otherwise "Could not determine CryptoProvider").
pub fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
use tokio_rustls::rustls;

/// A slow attempt gets this long before the next address is tried alongside it.
const CONNECT_STAGGER: std::time::Duration = std::time::Duration::from_millis(300);

/// Connects to `addr` ("host:port") the way browsers do ("Happy Eyeballs", RFC 8305): the
/// addresses alternate between IPv6 and IPv4, and when one attempt has not connected after
/// 300 ms the next starts alongside it; the first to connect wins. On a network whose IPv6
/// silently loses packets this costs 300 ms instead of the whole timeout (the relay could not
/// reach the mail service this way: its IPv6 sometimes took 9 s to connect).
pub async fn tcp_connect(addr: &str, timeout: std::time::Duration) -> Result<tokio::net::TcpStream> {
    let attempt = async {
        let found: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host(addr).await.with_context(|| format!("cannot resolve {addr}"))?.collect();
        connect_first(interleave_families(found)).await
    };
    tokio::time::timeout(timeout, attempt)
        .await
        .with_context(|| format!("TCP connection timed out: {addr}"))?
        .with_context(|| format!("TCP connection failed: {addr}"))
}

/// The first of `addrs` to connect, starting the next one after each stagger or failure.
async fn connect_first(addrs: Vec<std::net::SocketAddr>) -> Result<tokio::net::TcpStream> {
    {
        let mut pending = addrs.into_iter();
        let mut running = tokio::task::JoinSet::new();
        let mut last_err: Option<std::io::Error> = None;
        loop {
            if let Some(a) = pending.next() {
                running.spawn(tokio::net::TcpStream::connect(a));
            }
            if running.is_empty() {
                break;
            }
            let done = if pending.len() > 0 {
                tokio::select! {
                    done = running.join_next() => done,
                    _ = tokio::time::sleep(CONNECT_STAGGER) => continue,
                }
            } else {
                running.join_next().await
            };
            match done {
                Some(Ok(Ok(stream))) => return Ok(stream), // the others are aborted with the JoinSet
                Some(Ok(Err(e))) => last_err = Some(e),    // a failure starts the next address at once
                Some(Err(_)) => {}
                None => break,
            }
        }
        Err(match last_err {
            Some(e) => anyhow::Error::new(e),
            None => anyhow::anyhow!("no address found"),
        })
    }
}

/// IPv6 and IPv4 addresses taking turns, starting with the family the system prefers.
fn interleave_families(addrs: Vec<std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    let first_v6 = addrs.first().is_some_and(|a| a.is_ipv6());
    let (mut a, mut b): (std::collections::VecDeque<_>, std::collections::VecDeque<_>) =
        addrs.into_iter().partition(|x| x.is_ipv6() == first_v6);
    let mut out = Vec::with_capacity(a.len() + b.len());
    while !a.is_empty() || !b.is_empty() {
        out.extend(a.pop_front());
        out.extend(b.pop_front());
    }
    out
}

#[derive(Debug)]
struct FpVerifier {
    expected: Option<String>,
}

impl rustls::client::danger::ServerCertVerifier for FpVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match &self.expected {
            Some(fp) => {
                let norm = |s: &str| s.replace(':', "").to_lowercase();
                let got = super::fingerprint_full(end_entity.as_ref());
                if norm(&got) == norm(fp) {
                    Ok(rustls::client::danger::ServerCertVerified::assertion())
                } else {
                    tracing::warn!("CERTIFICATE MISMATCH! (possible MITM!)");
                    Err(rustls::Error::General("certificate fingerprint mismatch".into()))
                }
            }
            None => Err(rustls::Error::General(
                "no server fingerprint: RF_RV_FP is required".into(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Connect to the server over TLS.
/// If fp is given, the certificate fingerprint is pinned (for self-signed certificates).
/// Without fp, normal validation against the bundled root certificates is used
/// (with a domain + Let's Encrypt there is no need to deal with fingerprints).
pub async fn tls_connect(
    addr: &str,
    server_name: &str,
    fp: Option<String>,
) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let stream = tcp_connect(addr, std::time::Duration::from_secs(10)).await?;
    crate::tune_tcp(&stream);
    let config = match fp {
        Some(fp) => rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(FpVerifier { expected: Some(fp) }))
            .with_no_client_auth(),
        None => {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
    };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|_| anyhow::anyhow!("invalid server name"))?;
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        connector.connect(name, stream),
    )
    .await
    .context("TLS handshake timed out")?
    .context("TLS handshake failed")
}

/// Reads the server's current certificate fingerprint WITHOUT verifying it.
/// ONLY for TOFU (show it to the user on first connection and ask for confirmation).
/// No sensitive data is sent over this connection; after confirmation a pinned connection is used.
pub async fn fetch_server_fingerprint(addr: &str, server_name: &str) -> Result<String> {
    #[derive(Debug)]
    struct AcceptAny;
    impl rustls::client::danger::ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    let stream = tcp_connect(addr, std::time::Duration::from_secs(10)).await?;
    crate::tune_tcp(&stream);
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|_| anyhow::anyhow!("invalid server name"))?;
    let tls = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        connector.connect(name, stream),
    )
    .await
    .context("TLS handshake timed out")?
    .context("TLS handshake failed")?;
    let (_, conn) = tls.get_ref();
    let cert = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .context("server did not send a certificate")?;
    Ok(super::fingerprint_full(cert.as_ref()))
}
/// Server-side TLS acceptor (from certificate files).
pub fn tls_acceptor(
    cert_path: &str,
    key_path: &str,
) -> Result<tokio_rustls::TlsAcceptor> {
    use rustls_pemfile::{certs, pkcs8_private_keys, rsa_private_keys};
    use std::io::BufReader;

    let cert_file = std::fs::File::open(cert_path)
        .with_context(|| format!("could not open certificate: {cert_path}"))?;
    let mut reader = BufReader::new(cert_file);
    let certs: Vec<_> = certs(&mut reader).collect::<Result<_, _>>()?;
    if certs.is_empty() {
        anyhow::bail!("no certificate found in certificate file");
    }
    let key_file =
        std::fs::File::open(key_path).with_context(|| format!("could not open key: {key_path}"))?;
    let mut reader = BufReader::new(key_file);
    let keys = pkcs8_private_keys(&mut reader).collect::<Result<Vec<_>, _>>()?;
    if keys.is_empty() {
        let key_file = std::fs::File::open(key_path)?;
        let mut reader = BufReader::new(key_file);
        let rsa_keys = rsa_private_keys(&mut reader).collect::<Result<Vec<_>, _>>()?;
        let first = rsa_keys.into_iter().next().context("private key not found")?;
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, rustls::pki_types::PrivateKeyDer::Pkcs1(first))?;
        return Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)));
    }
    let key = keys.into_iter().next().context("private key not found")?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, rustls::pki_types::PrivateKeyDer::Pkcs8(key))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn families_take_turns() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let got = interleave_families(vec![a("[::1]:1"), a("[::2]:1"), a("[::3]:1"), a("1.1.1.1:1"), a("2.2.2.2:1")]);
        assert_eq!(got, vec![a("[::1]:1"), a("1.1.1.1:1"), a("[::2]:1"), a("2.2.2.2:1"), a("[::3]:1")]);
        let got = interleave_families(vec![a("1.1.1.1:1"), a("[::1]:1")]);
        assert_eq!(got, vec![a("1.1.1.1:1"), a("[::1]:1")]);
    }

    /// An address that never answers (like a broken IPv6 route) costs a moment, not the timeout.
    #[tokio::test]
    async fn a_silent_address_does_not_block_the_next() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        // TEST-NET-1: documentation addresses, never routed (silent or refused at once).
        let silent: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let started = std::time::Instant::now();
        let s = tokio::time::timeout(std::time::Duration::from_secs(5), connect_first(vec![silent, good])).await;
        assert!(s.expect("no timeout").is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn connects_by_name() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(tcp_connect(&format!("localhost:{port}"), std::time::Duration::from_secs(5)).await.is_ok());
        assert!(tcp_connect("127.0.0.1:1", std::time::Duration::from_secs(5)).await.is_err());
    }
}
