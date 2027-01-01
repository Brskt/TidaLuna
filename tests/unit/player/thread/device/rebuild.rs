//! Tests for `src/player/thread/device/rebuild.rs`, attached to it by `#[path]`.

#[cfg(target_os = "linux")]
use crate::player::thread::harness::harness;

/// A card opened while the server restarts would be busy on the server's return.
#[cfg(target_os = "linux")]
#[test]
fn a_host_whose_server_listed_opens_no_card() {
    use crate::player::thread::output::OutputDevice;
    let mut h = harness();
    h.player.outputs.server.hear(Some(Vec::new()));

    let device = h.player.resolve_output_device(super::OpenBy::Load);

    assert!(matches!(device, Ok(OutputDevice::Server(None))));
}
