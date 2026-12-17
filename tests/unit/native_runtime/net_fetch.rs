//! Tests for `src/native_runtime/net_fetch.rs`, attached to it by `#[path]`.

use super::*;
use serde_json::json;

/// `data:`/`blob:` are resolved in the child; only http(s) reaches Rust. Also refused: CONNECT,
/// TRACE and TRACK in any case, and an oversized body (on its base64 length, before any decode).
#[test]
fn a_fetch_request_outside_the_allowed_shape_is_rejected() {
    let with_method =
        |m: &str| json!({ "reqId": 1, "plugin": "P", "url": "https://h/p", "method": m });
    let oversized = "A".repeat(MAX_BODY_BYTES / 3 * 4 + 8);

    for (what, req) in [
        (
            "a file: url",
            json!({ "reqId": 1, "plugin": "P", "url": "file:///etc/passwd" }),
        ),
        ("method CONNECT", with_method("CONNECT")),
        ("method connect", with_method("connect")),
        ("method TRACE", with_method("TRACE")),
        ("method trace", with_method("trace")),
        ("method TRACK", with_method("TRACK")),
        (
            "a body over the cap",
            json!({
                "reqId": 1, "plugin": "P", "url": "https://h/p", "method": "POST", "body": oversized
            }),
        ),
    ] {
        assert!(
            parse_fetch_request(&req).is_err(),
            "{what} must be rejected"
        );
    }
}

// The process picks the id, or gives none: a fetch the app lost track of would hold one of the few
// places every plugin shares, for a plugin the user stopped.
#[tokio::test(flavor = "multi_thread")]
async fn no_fetch_outlives_its_process() {
    // Takes connections and answers none of them.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let owner = crate::plugins::name::PluginName::parse("Leaves").unwrap();
    let (host, _lines) = Host::recording(owner, super::super::Reach::Network);
    let fetch = |id: Value| dispatch(json!({ "reqId": id, "url": url }), host.clone());

    fetch(json!(null));
    fetch(json!(1));
    fetch(json!(1));
    host.retire(super::super::Retired::Left);
    fetch(json!(null));

    // Each fetch holds the host while it runs.
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(&host) > 1 {
            tokio::task::yield_now().await;
        }
    });
    assert!(ended.await.is_ok(), "a fetch still runs");
}

/// Answers every request with a cookie, and reports whether each request carried one.
async fn cookie_server() -> (String, tokio::sync::mpsc::UnboundedReceiver<bool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).await.unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let carried = String::from_utf8_lossy(&head)
                .to_ascii_lowercase()
                .contains("cookie: session=kept");
            let _ = seen_tx.send(carried);
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: session=kept; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    (base, seen_rx)
}

/// Each plugin process holds its own cookie jar: a request from another plugin, or from the same
/// plugin's later process after a reinstall, never carries these cookies.
#[tokio::test]
async fn one_plugins_cookies_never_reach_another_plugins_requests() {
    let (base, mut seen) = cookie_server().await;
    let owner = |raw: &str| crate::plugins::name::PluginName::parse(raw).unwrap();
    let detached = |raw| super::super::Host::detached(owner(raw), std::sync::Arc::new(|_| {}));
    let (a, b) = (detached("JarA"), detached("JarB"));

    for host in [&a, &a, &b] {
        host.client(RedirectMode::Manual)
            .get(&base)
            .send()
            .await
            .expect("the local server answers");
    }
    assert!(
        !seen.recv().await.unwrap(),
        "a first request carries no cookie"
    );
    assert!(seen.recv().await.unwrap(), "a plugin keeps its own cookies");
    assert!(!seen.recv().await.unwrap(), "another plugin got them");
}
