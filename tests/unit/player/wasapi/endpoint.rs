//! Tests for `src/player/wasapi/endpoint.rs`, attached to it by `#[path]`.
//!
//! Two pure surfaces sit under the exclusive negotiation: the candidate list, whose ORDER
//! decides which format the hardware is asked for first, and the init verdict, which reads
//! the HRESULT of a third-party error type. Neither needs a device.

use super::{InitVerdict, OpenFailure, judge_init, negotiate_format};
use wasapi::WasapiError;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_ENDPOINT_CREATE_FAILED, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED,
};
use windows::core::Error;

const RATE: u32 = 44_100;

fn labels(source_bps: u32) -> Vec<String> {
    negotiate_format(RATE, 2, source_bps)
        .into_iter()
        .map(|(_, _, label)| label)
        .collect()
}

/// A driver may take a source's depth in the packed container alone, and 16-bit truncates a
/// deeper one: every shape that holds 24 bits whole comes first.
#[test]
fn a_source_is_offered_16_bits_only_after_every_wider_shape() {
    for (source_bps, first) in [
        (16, "32c/16v Int"),
        (24, "32c/24v Int"),
        (32, "32c/32v Int"),
    ] {
        let expected = [first, "24c/24v Int", "32c/32v Float", "16c/16v Int"];
        assert_eq!(labels(source_bps), expected, "{source_bps}-bit source");
    }
}

/// 0x8889000E is the permanent class: taken for a transient lock it would keep retrying a mode
/// the user disabled, and the reverse demotes a mode that would work. 0x8889000F must fall
/// through to the next candidate: read as a lock it would abandon formats the device accepts.
#[test]
fn the_init_verdict_claims_only_its_own_codes() {
    for (code, in_use, mode_disabled) in [
        (AUDCLNT_E_DEVICE_IN_USE, true, false),
        (AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, false, true),
        (AUDCLNT_E_ENDPOINT_CREATE_FAILED, false, false),
    ] {
        let verdict = judge_init(WasapiError::Windows(Error::from_hresult(code)));
        assert_eq!(
            matches!(verdict, InitVerdict::Abort(OpenFailure::InUse(_))),
            in_use,
            "{code:?}"
        );
        assert_eq!(
            matches!(
                verdict,
                InitVerdict::Abort(OpenFailure::ExclusiveDisabled(_))
            ),
            mode_disabled,
            "{code:?}"
        );
    }
}
