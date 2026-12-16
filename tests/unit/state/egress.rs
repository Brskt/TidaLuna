//! Tests for `src/state/egress.rs`, attached to it by `#[path]`.

use super::{NotAdmitted, Pool, PoolFull, ReadFault};
use crate::state::{PLUGIN_CLIENT, plugin_client};
use crate::ui::hosts::PermittedUrl;
use futures_util::FutureExt as _;
use std::io::Write as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// Serves `body` gzip-compressed to one request.
async fn gzip_server(body: Vec<u8>) -> String {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&body).unwrap();
    let compressed = encoder.finish().unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            compressed.len()
        );
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(&compressed).await;
    });
    format!("http://127.0.0.1:{port}/reply")
}

/// A few compressed bytes a plugin's server sends must not expand past the cap in memory.
#[tokio::test]
async fn a_plugin_reply_past_the_cap_is_refused_after_decompression() {
    const CAP: usize = 64 * 1024;
    let url = gzip_server(vec![0u8; 16 * CAP]).await;
    let permitted = PermittedUrl::new(url::Url::parse(&url).unwrap()).unwrap();
    let client = plugin_client(&PLUGIN_CLIENT).await.unwrap();
    let resp = client.get(permitted).await.unwrap();
    assert!(matches!(resp.body(CAP).await, Err(ReadFault::Over(_))));
}

/// A flood of waiting requests is turned away, not queued for good.
#[tokio::test]
async fn a_caller_past_the_queue_cap_is_refused() {
    let pool = Pool::with_queue_cap(1, 1);
    let _held = pool.admit().await.unwrap();
    let waiting = pool.admit();
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    // Polled once: a cap that let it queue would leave it pending.
    assert!(matches!(pool.admit().now_or_never(), Some(Err(PoolFull))));
}

/// A request the page leaves while it waits gives back its place: a flood a plugin started and
/// abandoned does not keep the queue full.
#[tokio::test]
async fn a_cancel_while_waiting_frees_the_place_in_the_queue() {
    let pool = Pool::with_queue_cap(1, 1);
    let _held = pool.admit().await.unwrap();
    let cancel = CancellationToken::new();
    let waiting = pool.admit_unless(&cancel);
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    cancel.cancel();
    // Polled once: a wait that ignored the cancel would still be pending.
    assert!(matches!(
        waiting.now_or_never(),
        Some(Err(NotAdmitted::Cancelled))
    ));
    let next = pool.admit();
    tokio::pin!(next);
    assert!(futures_util::poll!(&mut next).is_pending());
}
