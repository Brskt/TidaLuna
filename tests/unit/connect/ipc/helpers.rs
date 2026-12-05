//! Tests for `src/connect/ipc/helpers.rs`, attached to it by `#[path]`.

use super::{Queued, ServerInfoClaim, TidalConnectController, await_delivery, channel};
use crate::connect::testing::{MockWsServer, live_controller};
use crate::connect::types::{Hearing, MdnsDevice, Payload, controller_notification};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

/// How long a test waits for an answer, which the mock never gives.
const SHORT: Duration = Duration::from_millis(50);

/// What a device sends reaches the page's listeners as the JSON value itself: a nested `__proto__`
/// key stays an own key, where an object literal would set the prototype the page's `in` tests read.
#[test]
fn a_device_field_reaches_the_page_as_its_json_value() {
    let media = serde_json::json!({
        "itemId": "i", "metadata": {},
        "__proto__": { "customData": {} },
        "customData": { "__proto__": { "audioQuality": "PEER" } },
    });
    let frame = serde_json::json!({ "command": "notifyMediaChanged", "mediaInfo": media });
    let Hearing::Heard {
        notice,
        payload: Payload::Field(Some(heard)),
    } = controller_notification(&frame)
    else {
        panic!("a media change is relayed as its mediaInfo");
    };
    let js =
        crate::app_state::js_emit_data(channel(notice), heard).expect("a JSON value serializes");

    let literal = js
        .strip_prefix(
            "if(typeof window.__LUNAR_IPC_EMIT__==='function')\
             window.__LUNAR_IPC_EMIT__(\"connect.media_changed\",JSON.parse(",
        )
        .and_then(|s| s.strip_suffix("));"))
        .expect("the data is one JSON.parse of a string literal");
    let text: String = serde_json::from_str(literal).expect("a JS string literal");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        media
    );
}

/// A media change the page's sagas would throw on is withheld: heard, it would end TIDAL's whole
/// saga tree. That is one with no `mediaInfo` object, or whose `mediaInfo` lacks `metadata`.
#[test]
fn a_media_change_without_a_media_info_object_is_withheld() {
    let absent = serde_json::json!({ "command": "notifyMediaChanged" });
    assert_eq!(
        controller_notification(&absent),
        Hearing::Withheld {
            media_info: "absent"
        }
    );
    for (media, kind) in [
        (serde_json::Value::Null, "null"),
        ("x".into(), "a string"),
        (
            serde_json::json!({ "itemId": "i", "mediaId": "1" }),
            "an object without metadata",
        ),
        (
            serde_json::json!({ "itemId": "i", "mediaId": "1", "metadata": null }),
            "an object without metadata",
        ),
    ] {
        let frame = serde_json::json!({ "command": "notifyMediaChanged", "mediaInfo": media });
        assert_eq!(
            controller_notification(&frame),
            Hearing::Withheld { media_info: kind },
            "{media}"
        );
    }
}

fn device() -> MdnsDevice {
    crate::connect::testing::device("d")
}

fn deliver(ctrl: &Mutex<TidalConnectController>, token: &str) -> ServerInfoClaim {
    super::deliver(
        ctrl,
        token,
        None,
        serde_json::json!({ "command": "updateServerInfo", "token": token }),
    )
}

fn queued(claim: ServerInfoClaim) -> Queued {
    match claim {
        ServerInfoClaim::Queued(queued) => queued,
        _ => panic!("owed"),
    }
}

/// A token the device never got must not stay recorded as handed over: the renderer's next
/// `setAuthentication` is the only thing that would send it again, and it would be skipped.
#[tokio::test]
async fn a_delivery_the_device_never_answers_is_given_back() {
    let mut server = MockWsServer::new().await.unwrap();
    let (ctrl, _, _conn) = live_controller(&mut server, &device()).await;

    let sent = await_delivery(&ctrl, queued(deliver(&ctrl, "a")), SHORT).await;
    assert!(sent.is_err(), "the device never answers");
    assert!(matches!(deliver(&ctrl, "a"), ServerInfoClaim::Queued(_)));
}

/// A frame the socket's write queue refused never left: the token must not stay recorded as
/// handed over, or the dedup would skip the next `setAuthentication` carrying it.
#[tokio::test]
async fn a_delivery_the_write_queue_refused_is_given_back() {
    let mut server = MockWsServer::new().await.unwrap();
    // The device never reads: the queue fills once the socket's buffers do.
    let (ctrl, _, _conn) = live_controller(&mut server, &device()).await;
    let padding = "x".repeat(1 << 20);
    let refused = (0..10_000)
        .map(|i| format!("t{i}"))
        .find(|token| {
            let command = serde_json::json!({
                "command": "updateServerInfo", "token": token, "padding": padding
            });
            matches!(
                super::deliver(&ctrl, token, None, command),
                ServerInfoClaim::Failed(_)
            )
        })
        .expect("the write queue fills up");
    assert!(!matches!(deliver(&ctrl, &refused), ServerInfoClaim::Held));
}

/// Two updates recorded in an order reach the device in that order, or it is left holding the one
/// the record says was replaced. Recording and queueing share one hold of the controller.
#[tokio::test(flavor = "multi_thread")]
async fn deliveries_reach_the_wire_in_the_order_they_were_recorded() {
    const THREADS: usize = 12;
    const EACH: usize = 5;
    let mut server = MockWsServer::new().await.unwrap();
    let (ctrl, _, mut conn) = live_controller(&mut server, &device()).await;

    let start = Arc::new(Barrier::new(THREADS));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (ctrl, start) = (ctrl.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                (0..EACH)
                    .map(|i| {
                        let token = format!("{t}-{i}");
                        let seq = queued(deliver(&ctrl, &token)).delivery.seq();
                        (token, seq)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let recorded: std::collections::HashMap<String, u64> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();

    let mut last = 0;
    for _ in 0..THREADS * EACH {
        let frame = conn.recv().await.expect("every delivery is sent");
        let seq = recorded[frame["token"].as_str().unwrap()];
        assert!(
            seq > last,
            "a delivery recorded earlier arrived after a later one"
        );
        last = seq;
    }
}

#[test]
fn js_emit_call_keeps_channel_in_one_string_literal() {
    // A backslash before a quote defeats a single-quote-only escape; the
    // channel must stay one inert JS string literal that round-trips.
    let evil = "x\\';alert(1)//";
    let js = crate::app_state::js_emit_call(evil, &[]);
    let inner = js
        .strip_prefix("if(typeof window.__LUNAR_IPC_EMIT__==='function')window.__LUNAR_IPC_EMIT__(")
        .and_then(|s| s.strip_suffix(");"))
        .expect("emit structure intact");
    let decoded: String =
        serde_json::from_str(inner).expect("channel is a valid JSON string literal");
    assert_eq!(decoded, evil);
}
