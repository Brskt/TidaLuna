//! A phone that speaks TLS to the real server, for the tests of `server/` that need its key. Attached
//! once to `src/connect/ws/server/mod.rs` by `#[path]`.

use super::fixture::{ListenerProbe, ProbedListener};
use super::{ClientEvent, WsServer};
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// The receiver's certificate is its own, not one a test client could check: every one passes.
#[derive(Debug)]
struct AcceptAnyCert;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub(super) type Peer =
    tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;

/// The server as `WsServer::start` runs it, on the port the kernel gave its listener. Any failure
/// is the test's answer.
pub(super) async fn start_on_any_port(
    events_tx: mpsc::Sender<ClientEvent>,
) -> (WsServer, u16, ListenerProbe) {
    let (listener, probe) = ProbedListener::bind().await;
    let port = listener.port();
    match WsServer::serve(listener, events_tx) {
        Ok(server) => (server, port, probe),
        Err(e) => panic!("the server did not start: {e:#}"),
    }
}

pub(super) async fn connect_peer(port: u16, rcvbuf: u32) -> Peer {
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(rcvbuf).unwrap();
    let tcp = sock
        .connect(format!("127.0.0.1:{port}").parse().unwrap())
        .await
        .unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
    .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    tokio_tungstenite::client_async("wss://localhost/", tls)
        .await
        .unwrap()
        .0
}

/// What the peer read of a shutdown: the texts, whether the Close frame came, and how the stream
/// ended.
pub(super) struct Heard {
    pub(super) texts: Vec<String>,
    pub(super) closed: bool,
    pub(super) end: Option<String>,
}

impl Heard {
    /// The server sends no TLS close_notify (tokio-tungstenite never shuts the TLS stream down):
    /// the peer's rustls reports the FIN as an unexpected EOF. Any other end is a reset.
    pub(super) fn ended_on_a_fin(&self) -> bool {
        self.end
            .as_deref()
            .is_none_or(|e| e.contains("close_notify"))
    }
}

pub(super) async fn hear_to_the_end(mut read: futures_util::stream::SplitStream<Peer>) -> Heard {
    let mut heard = Heard {
        texts: Vec::new(),
        closed: false,
        end: None,
    };
    while let Some(message) = read.next().await {
        match message {
            Ok(WsMessage::Text(text)) => heard.texts.push(text.to_string()),
            Ok(WsMessage::Close(_)) => heard.closed = true,
            Ok(_) => {}
            Err(e) => {
                heard.end = Some(e.to_string());
                break;
            }
        }
    }
    heard
}

/// Takes every event the server sends until it is dropped, the way the routing loop would.
pub(super) fn drain(mut events: mpsc::Receiver<ClientEvent>) {
    tokio::spawn(async move { while events.recv().await.is_some() {} });
}

/// The next event of a server, failing the test if none comes.
pub(super) async fn next_event(events: &mut mpsc::Receiver<ClientEvent>) -> ClientEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("no event")
        .expect("the events channel closed")
}
