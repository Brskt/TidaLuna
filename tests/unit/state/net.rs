//! Tests for `src/state/net.rs`, attached to it by `#[path]`.

use super::*;
use crate::state::HANG_GUARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Only a hang reaches it in real time. The bound under test elapses on a paused clock instead.
const SILENCE: Duration = HANG_GUARD;

/// What test 2's fixture sends before it goes silent.
const SENT: usize = 1024;

/// Answers one request with a head, then with `body` until the socket fails, then stays open
/// without a byte more. Returns the url to fetch.
async fn media_server(body: Option<usize>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1073741824\r\n\r\n")
            .await;
        match body {
            // As a CDN does: only TCP flow control holds it back while the client pauses.
            None => while sock.write_all(&[0u8; 16 * 1024]).await.is_ok() {},
            Some(len) => {
                let _ = sock.write_all(&vec![0u8; len]).await;
            }
        }
        let _ = sock.flush().await;
        std::future::pending::<()>().await;
    });
    format!("http://127.0.0.1:{port}/track.flac")
}

/// Answers each connection with `answer(n)`, `n` counting requests from 0, and records each
/// request head.
async fn scripted_server(
    answer: fn(usize) -> String,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            let n = {
                let mut seen = record.lock().unwrap();
                seen.push(String::from_utf8_lossy(&head).to_ascii_lowercase());
                seen.len() - 1
            };
            let _ = sock.write_all(answer(n).as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

fn redirect_to(status: &str, location: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn in_chain<E: std::error::Error + 'static>(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if e.is::<E>() {
            return true;
        }
        source = e.source();
    }
    false
}

fn permitted(url: &str) -> PermittedUrl {
    PermittedUrl::new(url::Url::parse(url).unwrap()).unwrap()
}

/// The budget a real load opens, far above anything these fixtures send.
fn load_budget() -> ByteBudget {
    ByteBudget::new(crate::audio::download::LOAD_BYTE_BUDGET)
}

// An open redirect on a host a plugin may reach must not carry its request, body and all, to a
// sign-in host. The hop is refused before it is sent: the record holds the first request alone.
#[tokio::test]
async fn a_plugin_request_never_follows_a_redirect_to_a_sign_in_host() {
    let (base, seen) =
        scripted_server(|_| redirect_to("302 Found", "https://auth.tidal.com/v1/x")).await;
    let request = OutboundRequest::from_object(
        &format!("{base}/start"),
        r#"{"method":"POST","body":"refresh_token=secret"}"#,
    )
    .unwrap();
    let Err(err) = PluginClient::build().unwrap().send(request, None).await else {
        panic!("the hop is refused");
    };
    assert!(in_chain::<crate::util::Refused>(&err), "{err:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

// The cap is no refusal: a chain that never ends is told apart from a forbidden host, and every
// hop up to the cap is followed.
#[tokio::test]
async fn a_redirect_chain_past_the_cap_fails_as_too_many_redirects() {
    let (base, seen) =
        scripted_server(|n| redirect_to("302 Found", &format!("/hop{}", n + 1))).await;
    let Err(err) = PluginClient::build()
        .unwrap()
        .get(permitted(&format!("{base}/hop0")))
        .await
    else {
        panic!("an endless chain must fail");
    };
    assert!(in_chain::<TooManyRedirects>(&err), "{err:?}");
    assert!(!in_chain::<crate::util::Refused>(&err), "{err:?}");
    assert_eq!(seen.lock().unwrap().len(), MAX_REDIRECT_HOPS + 1);
}

// A plugin's server that sends its head and then nothing would hold the request, its task and its
// socket for good: the request's whole life is bounded, the body's read included.
#[tokio::test]
async fn a_plugin_server_that_never_finishes_ends_at_the_timeout() {
    let url = media_server(Some(SENT)).await;
    let resp = PluginClient::build()
        .unwrap()
        .get(permitted(&url))
        .await
        .expect("the fixture answers");
    // Connected in real time: what remains is the silence, and it elapses in virtual time.
    tokio::time::pause();
    let outcome = tokio::time::timeout(PLUGIN_REQUEST_TIMEOUT * 2, resp.body(usize::MAX))
        .await
        .expect("the request's own bound ends it first");
    let Err(crate::state::ReadFault::Transport(e)) = outcome else {
        panic!("a body that never ends must fail");
    };
    assert!(e.is_timeout(), "{e}");
}

// Plugins keep their cookies across requests, as `plugin.fetch` does.
#[tokio::test]
async fn the_plugin_client_keeps_cookies_across_requests() {
    fn answer(_: usize) -> String {
        "HTTP/1.1 200 OK\r\nSet-Cookie: session=kept; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_string()
    }
    let (base, seen) = scripted_server(answer).await;
    let plugin = PluginClient::build().unwrap();
    for _ in 0..2 {
        assert!(plugin.get(permitted(&format!("{base}/a"))).await.is_ok());
    }
    assert!(seen.lock().unwrap()[1].contains("cookie: session=kept"));
}

// A HEAD declares the size its GET would send. `content_length()` counts the body this client
// got, always empty: read there, the page would never learn a track's size.
#[tokio::test]
async fn a_head_answer_hands_over_the_length_its_header_declares() {
    let (base, seen) = scripted_server(|_| {
        "HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nConnection: close\r\n\r\n".to_string()
    })
    .await;
    let resp = PluginClient::build()
        .unwrap()
        .head(permitted(&format!("{base}/track.flac")))
        .await
        .expect("the fixture answers");
    assert_eq!(resp.declared_length(), Some(1234));
    assert!(seen.lock().unwrap()[0].starts_with("head "));
}

fn headers(lengths: &[&'static str], encodings: &[&'static str]) -> reqwest::header::HeaderMap {
    use reqwest::header::{CONTENT_ENCODING, CONTENT_LENGTH, HeaderValue};
    let mut map = reqwest::header::HeaderMap::new();
    for length in lengths {
        map.append(CONTENT_LENGTH, HeaderValue::from_static(length));
    }
    for encoding in encodings {
        map.append(CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    map
}

// Over h1 a HEAD's Content-Length arrives unvalidated: hyper drops it only beside
// Transfer-Encoding, reqwest only for a lone gzip. A length that is not one plain number,
// or that counts a body still encoded, would show the page a wrong size with no error.
#[test]
fn a_declared_length_is_one_plain_number_of_an_unencoded_body() {
    assert_eq!(declared_length(&headers(&["1234"], &[])), Some(1234));
    assert_eq!(declared_length(&headers(&["0"], &[])), Some(0));
    assert_eq!(declared_length(&headers(&[], &[])), None);
    for garbled in ["abc", "+5", "-5", "", "55, 55", "99999999999999999999999"] {
        assert_eq!(
            declared_length(&headers(&[garbled], &[])),
            None,
            "{garbled:?}"
        );
    }
    assert_eq!(declared_length(&headers(&["55", "55"], &[])), None);
    assert_eq!(declared_length(&headers(&["55", "56"], &[])), None);
    assert_eq!(declared_length(&headers(&["77"], &["identity"])), Some(77));
    assert_eq!(declared_length(&headers(&["77"], &["Identity"])), Some(77));
    // RFC 9110 5.6.1.2: a recipient ignores empty list elements.
    assert_eq!(declared_length(&headers(&["77"], &[""])), Some(77));
    assert_eq!(
        declared_length(&headers(&["77"], &["identity, ,"])),
        Some(77)
    );
    for encodings in [
        &["zstd"][..],
        &["gzip,"],
        &["GZIP"],
        &["gzip, identity"],
        &["identity", "gzip"],
    ] {
        assert_eq!(
            declared_length(&headers(&["99"], encodings)),
            None,
            "{encodings:?}"
        );
    }
}

// A media URL comes from TIDAL's answer or from a plugin. One naming a sign-in host, or a malformed
// TIDAL host, is refused before any connection: nothing listens at these names here.
#[tokio::test]
async fn a_media_url_on_a_sign_in_or_malformed_tidal_host_is_never_sent() {
    let client = MediaClient::with_silence(SILENCE);
    for (url, expected) in [
        (
            "https://auth.tidal.com/track.flac",
            EgressRefusal::SignInHost,
        ),
        (
            "https://lgf.audio.tidal.com./track.flac",
            EgressRefusal::MalformedTidalHost,
        ),
    ] {
        let outcome = client.get(url, &load_budget()).send().await;
        assert!(
            matches!(outcome, Err(AudioFetchError::Refused(refusal)) if refusal == expected),
            "{url}: {:?}",
            outcome.err()
        );
    }
}

// A plugin or a peer names a media url, and the media clients reach TIDAL's media hosts alone:
// https, a label-boundary suffix, never a sign-in host inside them.
#[test]
fn a_media_url_is_reachable_on_tidals_media_hosts_alone() {
    for (url, reachable) in [
        ("https://lgf.audio.tidal.com/track.flac", true),
        ("https://auth.audio.tidal.com/track.flac", false),
        ("https://127.0.0.1/track.flac", false),
    ] {
        let parsed = url::Url::parse(url).expect("a valid url");
        assert_eq!(media_reachable(&parsed), reachable, "{url}");
    }
}

// A first url off the media hosts is refused before any connection.
#[tokio::test]
async fn a_media_url_off_the_media_hosts_is_refused_before_any_connection() {
    let (base, seen) = scripted_server(|_| {
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    })
    .await;
    let outcome = MediaClient::with_rule(SILENCE, media_reachable)
        .get(format!("{base}/track.flac"), &load_budget())
        .send()
        .await;
    assert!(
        matches!(
            outcome,
            Err(AudioFetchError::Refused(EgressRefusal::NotMediaHost))
        ),
        "{:?}",
        outcome.err()
    );
    assert!(seen.lock().unwrap().is_empty(), "a refused url was sent");
}

// An open redirect on an admitted host must not carry a media request to any other server. The
// hop is refused before it is sent, and it stays a refusal: a reconnect loop retries transport
// failures and stops on a refusal.
#[tokio::test]
async fn a_media_redirect_off_the_media_hosts_is_refused() {
    let (base, seen) =
        scripted_server(|_| redirect_to("302 Found", "https://evil.example/track.flac")).await;
    let outcome = MediaClient::with_silence(SILENCE)
        .get(format!("{base}/track.flac"), &load_budget())
        .send()
        .await;
    assert!(
        matches!(
            outcome,
            Err(AudioFetchError::Refused(EgressRefusal::RedirectedToRefused))
        ),
        "{:?}",
        outcome.err()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

// A body with no declared length, from a host a plugin or a peer named, reaches the read loop
// with nothing to refuse at the send. It ends at the load's budget, and not a byte past it is
// handed over.
#[tokio::test]
async fn a_body_past_the_budget_fails_without_handing_over_the_excess() {
    fn chunked(_: usize) -> String {
        let chunk = format!("400\r\n{}\r\n", "a".repeat(1024));
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{}0\r\n\r\n",
            chunk.repeat(4)
        )
    }
    const LIMIT: u64 = 1500;
    let (base, _) = scripted_server(chunked).await;
    let mut body = MediaClient::with_silence(SILENCE)
        .get(format!("{base}/track.flac"), &ByteBudget::new(LIMIT))
        .send()
        .await
        .expect("a body with no declared length is not refused at the send")
        .body();
    let mut handed = 0u64;
    let end = loop {
        match body.next().await {
            Some(Ok(frame)) => handed += frame.len() as u64,
            other => break other,
        }
    };
    assert!(
        matches!(end, Some(Err(AudioFetchError::OverBudget(_)))),
        "the body ended otherwise: {end:?}"
    );
    assert!(
        handed <= LIMIT,
        "{handed} bytes handed over a {LIMIT}-byte budget"
    );
}

// The governor holds a download between two reads for as long as playback is paused. reqwest
// 0.13.5's `read_timeout` counted that wait, and every resume after 15 s reconnected for nothing.
#[tokio::test]
async fn a_pause_between_two_reads_costs_nothing() {
    let client = MediaClient::with_silence(SILENCE);
    let mut body = client
        .get(media_server(None).await, &load_budget())
        .send()
        .await
        .expect("the fixture answers")
        .body();
    body.next()
        .await
        .expect("a first frame")
        .expect("the first read succeeds");

    // The pause outlasts the bound in virtual time, while the read after it runs on the real clock.
    tokio::time::pause();
    tokio::time::advance(SILENCE * 2).await;
    tokio::time::resume();

    let after = body.next().await;
    assert!(
        matches!(after, Some(Ok(_))),
        "a read after the pause failed: {after:?}"
    );
}

// Without the bound, a server that keeps the connection and stops sending holds the download
// for good.
#[tokio::test]
async fn a_body_that_goes_silent_ends_at_the_bound() {
    let client = MediaClient::with_silence(SILENCE);
    let mut body = client
        .get(media_server(Some(SENT)).await, &load_budget())
        .send()
        .await
        .expect("the fixture answers")
        .body();
    let mut received = 0;
    while received < SENT {
        received += body
            .next()
            .await
            .expect("the body goes on")
            .expect("a read before the silence succeeds")
            .len();
    }

    // Every byte is in: what remains is the silence, and it elapses in virtual time.
    tokio::time::pause();
    let outcome = tokio::time::timeout(SILENCE * 4, async {
        loop {
            match body.next().await {
                Some(Ok(_)) => continue,
                other => break other,
            }
        }
    })
    .await
    .expect("a silent body must end");
    assert!(
        matches!(outcome, Some(Err(AudioFetchError::Stalled))),
        "a silent body ended otherwise: {outcome:?}"
    );
}
