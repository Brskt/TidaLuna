//! Tests for `src/ui/client/ipc_gate.rs`, attached to it by `#[path]`.

use super::{
    IpcQueryHandler, PrivilegedGate, UNTRUSTED_MAX_REQUEST_BYTES, is_invoke_channel,
    is_privileged_channel, privileged_gate, trusted_via_memo,
};
use crate::ui::nav::PageKind;

/// An envelope serde refuses (a lone surrogate escape) is answered 400: an "ok" would tell a
/// caller waiting on the reply that its work was done.
#[test]
fn a_request_that_does_not_parse_is_refused_and_never_acked() {
    use crate::ipc::plugin::testing::Heard;
    use cef::wrapper::message_router::BrowserSideHandler;
    let request = r#"{"channel":"x","args":["\ud800"],"id":"1"}"#;
    let (callback, heard) = Heard::callback();
    assert!(IpcQueryHandler::default().on_query_str(None, None, 1, request, false, callback));
    assert_eq!(
        Heard::answers(&heard),
        [(400, "IPC request does not parse".to_owned())]
    );
}

/// An untrusted frame's request over its limit is refused before the parse: a frame that no sender
/// of ours runs in would otherwise hold the UI thread on a full trusted-size parse.
#[test]
fn an_untrusted_frame_is_refused_a_request_over_its_limit_before_the_parse() {
    use crate::ipc::plugin::testing::Heard;
    use cef::wrapper::message_router::BrowserSideHandler;
    let request = "x".repeat(UNTRUSTED_MAX_REQUEST_BYTES + 1);
    let (callback, heard) = Heard::callback();
    assert!(IpcQueryHandler::default().on_query_str(None, None, 1, &request, false, callback));
    assert_eq!(
        Heard::answers(&heard),
        [(413, "IPC request too large".to_owned())]
    );
}

/// A channel left out of the list is answered "ok" before its handler runs: a clip asking for the
/// codec would read a stale snapshot instead of waiting on the supervisor's step.
#[test]
fn the_codec_ask_is_an_invoke_channel() {
    assert!(is_invoke_channel("settings.video_codec_ask"));
}

/// The memo follows the direct classification for every url, through a hit and a thrash.
#[test]
fn trust_memo_keeps_the_direct_classification_across_hits_and_thrash() {
    let mut memo = None;
    for (url, trusted) in [
        ("https://desktop.tidal.com/", true),
        ("https://desktop.tidal.com/login", true),
        ("https://desktop.tidal.com/login/auth", true),
        ("https://login.tidal.com/authorize", true),
        ("tidal://login/auth", true),
        ("https://evil.example.com/", false),
        ("not a url", false),
        ("https://desktop.tidal.com/", true),
        ("https://desktop.tidal.com/", true),
        ("https://evil.example.com/", false),
        ("https://desktop.tidal.com/", true),
        ("https://evil.example.com/", false),
    ] {
        let direct = !matches!(PageKind::classify(url), PageKind::External);
        let verdict = trusted_via_memo(&mut memo, url.to_string());
        assert_eq!(verdict, direct, "memoized verdict diverged for {url}");
        assert_eq!(verdict, trusted, "{url}");
    }
}

/// A privileged channel called with an id (invoke) from an untrusted frame gets a 403, not a
/// silent ok, whatever the dispatch list says. With no id there is no JS consumer: drop with an ack.
#[test]
fn an_untrusted_frame_is_refused_a_privileged_channel_and_nothing_else() {
    for (privileged, trusted, has_id, expected) in [
        (true, false, true, PrivilegedGate::Refuse403),
        (true, false, false, PrivilegedGate::DropAck),
        (true, true, true, PrivilegedGate::Allow),
        (true, true, false, PrivilegedGate::Allow),
        (false, false, true, PrivilegedGate::Allow),
        (false, false, false, PrivilegedGate::Allow),
    ] {
        assert_eq!(
            privileged_gate(privileged, trusted, has_id),
            expected,
            "privileged: {privileged}, trusted: {trusted}, has id: {has_id}"
        );
    }
}

/// Refused to an untrusted frame: `parse_dash`, the session (`jsrt.*`), `window.navigate_self`,
/// `window.open_url` and `player.devices.*` (they switch the OS output); playback and page chrome
/// stay open.
#[test]
fn only_the_channels_that_reach_the_session_the_os_or_the_dash_parser_are_privileged() {
    for (channel, privileged) in [
        ("player.parse_dash", true),
        ("player.play", false),
        ("player.load_dash", false),
        ("jsrt.session_clear", true),
        ("window.navigate_self", true),
        ("window.minimize", false),
        ("window.open_url", true),
        ("player.devices.get", true),
        ("player.devices.set", true),
    ] {
        assert_eq!(is_privileged_channel(channel), privileged, "{channel}");
    }
}
