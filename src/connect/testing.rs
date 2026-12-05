//! Test-only helpers for the connect module.
//!
//! `MockWsServer` is a plain-WS (not WSS) server that listens on a
//! randomly-assigned localhost port and stands in for a mobile device:
//! the code under test dials in, and the accepted connection stays open
//! for as long as the test holds it. TLS is intentionally out
//! of scope here: the crypto layer is orthogonal to the protocol
//! state-machine logic under test, and a plain server avoids the
//! need for test certificates.
//!
//! Typical use:
//!
//! ```ignore
//! let mut server = MockWsServer::new().await;
//! let url = server.url();             // connect the SUT to this
//! let _conn = server.accept().await;  // wait for the SUT to dial in, and keep it open
//! ```

#![cfg(test)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async};

use crate::connect::controller::TidalConnectController;
use crate::connect::types::{DeviceType, MdnsDevice};
use crate::connect::ws::client::WsClient;

/// A loopback TIDAL Connect device named `fullname`.
pub fn device(fullname: &str) -> MdnsDevice {
    MdnsDevice {
        addresses: vec!["127.0.0.1".into()],
        friendly_name: "n".into(),
        fullname: fullname.into(),
        id: "id".into(),
        port: 1,
        device_type: DeviceType::TidalConnect,
    }
}

/// A mock websocket server bound to a random loopback port.
///
/// The accept loop runs on a background task; incoming connections
/// are handed to the caller via `accept()`.
pub struct MockWsServer {
    addr: SocketAddr,
    incoming_rx: mpsc::Receiver<MockWsConnection>,
    _accept_task: JoinHandle<()>,
}

impl MockWsServer {
    /// Bind to `127.0.0.1:0`, start an accept loop, and return a handle.
    pub async fn new() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind mock ws listener")?;
        let addr = listener.local_addr().context("local_addr")?;

        let (tx, incoming_rx) = mpsc::channel::<MockWsConnection>(8);

        let accept_task = tokio::spawn(async move {
            loop {
                let (stream, _peer) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let ws = match accept_async(stream).await {
                    Ok(ws) => ws,
                    Err(_) => continue,
                };
                if tx.send(MockWsConnection { stream: ws }).await.is_err() {
                    // Receiver dropped, server is shutting down.
                    break;
                }
            }
        });

        Ok(Self {
            addr,
            incoming_rx,
            _accept_task: accept_task,
        })
    }

    /// `ws://host:port` URL the SUT should dial.
    pub fn url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Wait for the next incoming connection. Returns `None` if the
    /// server was dropped or the accept loop died.
    pub async fn accept(&mut self) -> Option<MockWsConnection> {
        self.incoming_rx.recv().await
    }
}

/// A controller with a session on `device` that TIDAL was told started, the generation its
/// socket was installed at, and the connection that keeps that socket open.
pub async fn live_controller(
    server: &mut MockWsServer,
    device: &MdnsDevice,
) -> (Arc<Mutex<TidalConnectController>>, u64, MockWsConnection) {
    let port = server.port();
    let (event_tx, _events) = mpsc::channel(8);
    let dialing =
        tokio::spawn(async move { WsClient::connect("127.0.0.1", port, true, event_tx).await });
    let conn = server.accept().await.expect("accept");
    let ws = Arc::new(dialing.await.unwrap().expect("dial"));

    let mut ctrl = TidalConnectController::new(None);
    let adopted = ctrl.adopt_started(ws, device, "s1".to_string(), false);
    (Arc::new(Mutex::new(ctrl)), adopted.conn_gen, conn)
}

/// An accepted server-side websocket connection, open for as long as it is held.
pub struct MockWsConnection {
    stream: WebSocketStream<TcpStream>,
}

impl MockWsConnection {
    /// The next frame the code under test sent, `None` once the connection is closed or a frame
    /// is not JSON.
    pub async fn recv(&mut self) -> Option<serde_json::Value> {
        loop {
            match self.stream.next().await? {
                Ok(Message::Text(text)) => return serde_json::from_str(&text).ok(),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    /// What the code under test wrote within `within`, in order: each JSON frame's command, `<close>`
    /// for a Close frame, then `<eof>` when the stream ended or `<open>` when it did not. Pings are
    /// left out: the heartbeat's first one lands wherever the scheduler puts it.
    pub async fn wire_until_end(&mut self, within: std::time::Duration) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            match tokio::time::timeout_at(deadline, self.stream.next()).await {
                Err(_) => seen.push("<open>".to_string()),
                Ok(None) | Ok(Some(Err(_))) => seen.push("<eof>".to_string()),
                Ok(Some(Ok(Message::Text(text)))) => {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                    seen.push(frame["command"].as_str().unwrap_or("?").to_string());
                    continue;
                }
                Ok(Some(Ok(Message::Close(_)))) => {
                    seen.push("<close>".to_string());
                    continue;
                }
                Ok(Some(Ok(_))) => continue,
            }
            return seen;
        }
    }

    /// Sends the code under test a Close, then reads as `wire_until_end` does.
    pub async fn close_then_wire_until_end(&mut self, within: std::time::Duration) -> Vec<String> {
        self.stream
            .send(Message::Close(None))
            .await
            .expect("send the Close");
        self.wire_until_end(within).await
    }

    /// Sends the code under test a frame, as the device would.
    pub async fn send(&mut self, frame: serde_json::Value) {
        self.stream
            .send(Message::Text(frame.to_string().into()))
            .await
            .expect("send to the code under test");
    }
}

/// A TLS acceptor that presents TIDAL's public server certificate but signs its handshake with no
/// key: a peer holding the certificate without its key. rustls checks key against certificate only
/// in `with_single_cert`, not in `CertifiedKey::new`. It speaks only the `versions` given.
pub fn keyless_tls_acceptor(
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> tokio_rustls::TlsAcceptor {
    static CERT_PEM: &[u8] = include_bytes!("ws/certs/tidal_server_cert.pem");
    let certs = rustls_pemfile::certs(&mut &CERT_PEM[..])
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("the tracked server certificate parses");
    let key = rustls::sign::CertifiedKey::new(certs, Arc::new(Keyless));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(versions)
    .expect("versions the provider supports")
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(FixedCert(Arc::new(key))));
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// Whether `e` is the refusal of a handshake signature the certificate's key did not make.
pub fn is_bad_signature(e: &std::io::Error) -> bool {
    matches!(
        e.get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>()),
        Some(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadSignature
        ))
    )
}

#[derive(Debug)]
struct FixedCert(Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for FixedCert {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

/// Signs with RSA-PSS, the scheme the certificate's RSA key allows, but a signature of no key.
#[derive(Debug)]
struct Keyless;

impl rustls::sign::SigningKey for Keyless {
    fn choose_scheme(
        &self,
        offered: &[rustls::SignatureScheme],
    ) -> Option<Box<dyn rustls::sign::Signer>> {
        offered
            .contains(&rustls::SignatureScheme::RSA_PSS_SHA256)
            .then(|| Box::new(KeylessSigner) as Box<dyn rustls::sign::Signer>)
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        rustls::SignatureAlgorithm::RSA
    }
}

#[derive(Debug)]
struct KeylessSigner;

impl rustls::sign::Signer for KeylessSigner {
    fn sign(&self, _: &[u8]) -> std::result::Result<Vec<u8>, rustls::Error> {
        Ok(vec![0x42; 256])
    }

    fn scheme(&self) -> rustls::SignatureScheme {
        rustls::SignatureScheme::RSA_PSS_SHA256
    }
}
