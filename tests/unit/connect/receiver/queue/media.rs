//! Tests for `src/connect/receiver/queue/media.rs`, attached to it by `#[path]`.
//!
//! The queue-item transform is pure, and the length it resolves is the only one a connected
//! controller is ever told for a track.

use super::{
    Answer, ParsedManifest, Unreadable, Unresolvable, parse_bts_manifest, parse_dash_manifest,
    queue_item_to_named,
};
use crate::connect::types::{LoadSource, MediaInfo, QueueItem, ResolvedStream};
use serde_json::json;
use std::num::NonZeroU32;

/// A window item as the wire sends it, carrying only what the test is about beside its ids.
fn item(fields: serde_json::Value) -> QueueItem {
    let mut wire = json!({ "item_id": "i-1", "media_id": "88264189" });
    let object = wire.as_object_mut().expect("built as an object");
    for (key, value) in fields.as_object().expect("fields is an object") {
        object.insert(key.clone(), value.clone());
    }
    serde_json::from_value(wire).expect("the two ids are all the wire requires")
}

fn resolved_duration(fields: serde_json::Value) -> Option<u64> {
    queue_item_to_named(&item(fields))
        .metadata
        .and_then(|m| m.duration)
}

/// A window item's own `duration_ms` backs a `display_info` that carries none and loses to one that
/// does; absent stays `None`, as zero would be written as a zero-second track. It once sat behind an
/// `.or()` inside the `display_info` branch: an item with a length and no display info lost it.
#[test]
fn an_items_length_is_resolved_from_display_info_first_then_its_own_field() {
    for (fields, expected) in [
        (json!({ "duration_ms": 214_000 }), Some(214_000)),
        (
            json!({ "duration_ms": 1, "display_info": { "duration_ms": 214_000 } }),
            Some(214_000),
        ),
        (
            json!({ "duration_ms": 214_000, "display_info": { "title": "Automatic" } }),
            Some(214_000),
        ),
        (json!({}), None),
    ] {
        assert_eq!(resolved_duration(fields.clone()), expected, "{fields}");
    }
}

fn playback_info(fields: serde_json::Value) -> ResolvedStream {
    ResolvedStream::from_playbackinfo(&fields)
}

/// The controller asks `HI_RES_LOSSLESS`; the answer names what came back, and that plays. A lossy
/// tier carries no bit depth: nothing is invented, and a value that does not fit stays out.
#[test]
fn the_stream_is_what_the_playbackinfo_answer_names_and_nothing_it_omits_or_mistypes() {
    for (answer, expected) in [
        (
            json!({
                "audioQuality": "LOSSLESS",
                "audioMode": "STEREO",
                "bitDepth": 16,
                "sampleRate": 44_100,
                "manifestMimeType": "application/vnd.tidal.bts",
            }),
            ResolvedStream {
                audio_quality: Some("LOSSLESS".to_string()),
                audio_mode: Some("STEREO".to_string()),
                bit_depth: NonZeroU32::new(16),
                sample_rate: NonZeroU32::new(44_100),
            },
        ),
        (
            json!({ "audioQuality": "HIGH", "bitDepth": null, "sampleRate": "44100" }),
            ResolvedStream {
                audio_quality: Some("HIGH".to_string()),
                ..ResolvedStream::default()
            },
        ),
        (
            json!({ "sampleRate": 5_000_000_000_u64 }),
            ResolvedStream::default(),
        ),
        (json!({}), ResolvedStream::default()),
    ] {
        assert_eq!(playback_info(answer.clone()), expected, "{answer}");
    }
}

#[test]
fn the_page_hears_the_stream() {
    let mut media = MediaInfo::from(queue_item_to_named(&item(json!({}))));
    media.stream = Some(playback_info(
        json!({ "audioQuality": "HIGH", "sampleRate": 48_000 }),
    ));

    let page = media.page_payload();
    assert_eq!(page["mediaId"], "88264189");
    assert_eq!(page["stream"]["audioQuality"], "HIGH");
    assert_eq!(page["stream"]["sampleRate"], 48_000);
    assert!(page["stream"]["bitDepth"].is_null());
}

/// An iOS token's FairPlay HLS counts as locked: another token may get one the receiver reads.
#[test]
fn an_ios_tokens_hls_manifest_is_locked() {
    let answer = Answer {
        mime: "application/vnd.apple.mpegurl".to_string(),
        manifest: b"#EXTM3U".to_vec(),
        stream: ResolvedStream::default(),
    };
    assert!(matches!(answer.parse(), Err(Unreadable::Locked(_))));
}

/// Told of a 401 on this PC's session, the phone would send its own token again, with no end.
#[test]
fn a_401_on_this_pcs_session_is_not_the_phones_to_renew() {
    let expired = Unresolvable::TokenExpired("body".to_string()).of_own_session();
    assert!(matches!(expired, Unresolvable::Refused(None)));
}

/// A locked manifest is told apart, never played as noise, and a clear stream is not decrypted.
#[test]
fn a_manifest_under_drm_is_locked() {
    for (encryption, expected) in [
        ("OLD_AES", Some("k")),
        ("NONE", Some("")),
        ("WIDEVINE", None),
        ("", None),
    ] {
        let manifest =
            json!({ "urls": ["https://h/track"], "encryptionType": encryption, "keyId": "k" });
        let key = match parse_bts_manifest(manifest.to_string().as_bytes()) {
            Ok(ParsedManifest {
                source: LoadSource::Direct(source),
                ..
            }) => Some(source.key),
            Err(Unreadable::Locked(_)) => None,
            _ => panic!("neither a key nor a lock for {encryption:?}"),
        };
        assert_eq!(key.as_deref(), expected, "{encryption:?}");
    }

    let dash = parse_dash_manifest(b"<MPD><ContentProtection/></MPD>");
    assert!(matches!(dash, Err(Unreadable::Locked(_))));
}
