use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_cert_signed_by_trust_anchor;
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, RootCertStore};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use std::sync::Arc;
use tokio_rustls::TlsAcceptor;

const TIDAL_TS_CA_PEM: &str = include_str!("certs/tidal_ts_ca.pem");
const TIDAL_ROOT_CA_PEM: &str = include_str!("certs/tidal_root_ca.pem");

/// Build a rustls ClientConfig that trusts only the TIDAL CA bundle
/// and skips hostname verification (devices are addressed by IP, not DNS).
pub(crate) fn tidal_client_tls_config() -> anyhow::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = tidal_server_verifier(tidal_root_store()?, &provider);

    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok(Arc::new(config))
}

fn tidal_root_store() -> anyhow::Result<RootCertStore> {
    let mut root_store = RootCertStore::empty();
    for pem in [TIDAL_TS_CA_PEM, TIDAL_ROOT_CA_PEM] {
        let mut reader = std::io::BufReader::new(pem.as_bytes());
        for cert in rustls_pemfile::certs(&mut reader) {
            root_store.add(cert?)?;
        }
    }
    Ok(root_store)
}

fn tidal_server_verifier(
    roots: RootCertStore,
    provider: &CryptoProvider,
) -> Arc<dyn ServerCertVerifier> {
    Arc::new(TidalChainVerifier {
        roots,
        algs: provider.signature_verification_algorithms,
    })
}

/// Accepts a certificate whose chain verifies, at `now`, to a TIDAL root for server use. The name
/// dialled is no part of it: devices are dialled by IP, and TIDAL's controller ignores it too
/// (`checkServerIdentity: () => null`). It proves a TIDAL-issued key, not which device holds it.
#[derive(Debug)]
struct TidalChainVerifier {
    roots: RootCertStore,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for TidalChainVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.algs.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Build a TLS acceptor using the embedded TIDAL Connect server cert+key.
#[cfg(has_connect_server_key)]
pub(super) fn build_tls_acceptor() -> anyhow::Result<TlsAcceptor> {
    use rustls::ServerConfig;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    static CERT_PEM: &[u8] = include_bytes!("certs/tidal_server_cert.pem");
    static KEY_PEM: &[u8] = include_bytes!("certs/tidal_server_key.pem");

    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut &CERT_PEM[..]).collect::<Result<Vec<_>, _>>()?;
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut &KEY_PEM[..])
        .map_err(|e| anyhow::anyhow!("Failed to parse private key: {}", e))?
        .ok_or_else(|| anyhow::anyhow!("No private key found in PEM"))?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;

    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Stand-in for a build the server key never reached, `include_bytes!` having no way to
/// take a file that is absent. `ConnectReceiver::start` gives up on this error before it
/// reaches the mDNS advertiser, leaving such a build to announce no receiver at all.
#[cfg(not(has_connect_server_key))]
pub(super) fn build_tls_acceptor() -> anyhow::Result<TlsAcceptor> {
    anyhow::bail!("no TIDAL Connect server key was bundled at build time")
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/ws/tls.rs"]
mod tests;
