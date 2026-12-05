use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

use super::*;

const SERVER_CERT_PEM: &str =
    include_str!("../../../../src/connect/ws/certs/tidal_server_cert.pem");

/// A fixed instant inside the server certificate's validity (2021-05-18 to 2031-05-16).
fn now() -> UnixTime {
    UnixTime::since_unix_epoch(Duration::from_secs(1_800_000_000))
}

fn server_cert() -> CertificateDer<'static> {
    rustls_pemfile::certs(&mut SERVER_CERT_PEM.as_bytes())
        .next()
        .expect("a certificate in the PEM")
        .expect("a parsable certificate")
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

#[test]
fn a_tidal_issued_certificate_is_accepted_under_any_name() {
    let verifier = tidal_server_verifier(tidal_root_store().unwrap(), &provider());
    for dialled in ["192.168.1.20", "tidal-device.local"] {
        let name = ServerName::try_from(dialled).unwrap();
        let verdict = verifier.verify_server_cert(&server_cert(), &[], &name, &[], now());
        assert!(verdict.is_ok(), "dialled as {dialled}: {verdict:?}");
    }
}

/// The clock of [`now`]: a handshake reads the time from its config, and the certificate these
/// tests present stops verifying on 2031-05-16.
#[derive(Debug)]
struct FixedClock;

impl rustls::time_provider::TimeProvider for FixedClock {
    fn current_time(&self) -> Option<UnixTime> {
        Some(now())
    }
}

/// A handshake of the production client config against `acceptor`, its clock alone replaced.
async fn handshake(acceptor: tokio_rustls::TlsAcceptor) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = acceptor.accept(tcp).await;
    });
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let mut config = Arc::unwrap_or_clone(tidal_client_tls_config().unwrap());
    config.time_provider = Arc::new(FixedClock);
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
        .map(drop)
}

/// The handshake signature is the proof a peer holds the key of the certificate it presents: one
/// that does not verify under that key is refused, in each version the client speaks.
#[tokio::test]
async fn a_peer_without_the_certificates_key_is_refused() {
    use crate::connect::testing::{is_bad_signature, keyless_tls_acceptor};
    for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
        let refused = handshake(keyless_tls_acceptor(&[version]))
            .await
            .expect_err("a keyless peer completed the handshake");
        assert!(is_bad_signature(&refused), "{version:?}: {refused:?}");
    }
}

/// A device holding TIDAL's certificate and its key completes the handshake under the production
/// config: the receiver's own acceptor stands in for it.
#[cfg(has_connect_server_key)]
#[tokio::test]
async fn a_peer_with_the_certificates_key_is_accepted() {
    handshake(build_tls_acceptor().unwrap()).await.unwrap();
}

#[test]
fn a_chain_that_does_not_reach_a_tidal_root_is_refused() {
    // The leaf is issued by the TS CA: with the Root CA alone and no intermediate, no chain exists.
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut TIDAL_ROOT_CA_PEM.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let verifier = tidal_server_verifier(roots, &provider());
    let name = ServerName::try_from("192.168.1.20").unwrap();
    let verdict = verifier.verify_server_cert(&server_cert(), &[], &name, &[], now());
    assert!(
        matches!(verdict, Err(Error::InvalidCertificate(_))),
        "{verdict:?}"
    );
}
