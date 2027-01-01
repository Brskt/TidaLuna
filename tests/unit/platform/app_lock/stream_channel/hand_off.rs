//! Tests for `src/platform/app_lock/stream_channel/hand_off.rs`, attached to it by `#[path]`.

use super::*;
use crate::platform::app_lock::stream_channel::tests::in_a_second;

/// A candidate that fails for a reason other than absence outweighs an absent one, in either
/// order: the holder may sit behind it, and "nothing listens" would earn the retry meant for a
/// holder still binding.
#[test]
fn a_candidate_that_cannot_be_reached_outweighs_an_absent_one() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("f");
    std::fs::write(&file, b"").expect("a regular file");
    // A path under a regular file fails with `ENOTDIR`, root or not.
    let unreachable = file.join("a.sock");
    let absent = dir.path().join("absent.sock");
    for paths in [[unreachable.clone(), absent.clone()], [absent, unreachable]] {
        let attempt = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
        assert_eq!(attempt.link, HandOff::Failed, "{paths:?}");
    }
}

/// A path too long for a socket can never host a holder: it says nothing about one, and the
/// absent candidate beside it still reads as a holder that has not bound yet.
#[test]
fn a_candidate_too_long_for_a_socket_is_left_out_of_the_verdict() {
    let dir = tempfile::tempdir().expect("a directory");
    // As long as the whole address: no `sun_path` can hold it.
    let too_long = dir
        .path()
        .join("d".repeat(std::mem::size_of::<libc::sockaddr_un>()));
    let paths = [dir.path().join("absent.sock"), too_long.clone()];
    let attempt = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
    assert_eq!(attempt.link, HandOff::NoListener);

    // Alone, it leaves nothing to wait for: counted as absent, it would earn the retry.
    let attempt = connect_and_send(&[too_long], Some("tidal://album/1"), in_a_second());
    assert_eq!(attempt.link, HandOff::Failed);
}
