//! Tests for `src/player/thread/volume.rs`, attached to it by `#[path]`.

use crate::player::thread::PlayerThread;
use crate::player::thread::harness::{Callback, Driven, driven, held_count};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// A receiver session started before any page plays at the level the last launch left, not at
/// full scale: the thread's gain starts there.
#[test]
fn the_thread_starts_at_the_restored_level() {
    let (_cmd_tx, cmd_rx) = mpsc::channel();
    let callback: Callback = Box::new(|_| {});
    let restored = crate::player::Volume::from_percent(40.0);
    let player = PlayerThread::new(
        cmd_rx,
        callback,
        false,
        Some(restored),
        Arc::new(Mutex::new(None)),
        crate::audio::bandwidth::GovernorHandle::ungoverned(),
        crate::player::normalization::Normalization::default(),
    );
    assert_eq!(f32::from_bits(player.volume.load(Relaxed)), 0.4);
    // On Windows the restored level also seeds the OS session and the exclusive/ASIO gain.
    #[cfg(target_os = "windows")]
    {
        assert!(player.volume_baseline_established);
        assert_eq!(f32::from_bits(player.last_volume.load(Relaxed)), 0.4);
        assert_eq!(f32::from_bits(player.exclusive_gain.load(Relaxed)), 0.4);
    }
}

/// One pass of `run()` over a player whose volume sync toggle muted the output and has had its
/// silent callback.
fn lifting_the_toggle_mute(
    before: impl FnOnce(&mut PlayerThread<Callback>),
) -> (Driven, Arc<AtomicBool>) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let mut driven = driven(cmd_rx, Box::new(|_| {}));
    let muted = Arc::new(AtomicBool::new(true));
    driven.player.cpal_muted = Some(muted.clone());
    driven.player.cpal_mute_ack = Some(Arc::new(AtomicBool::new(true)));
    driven.player.pending_unmute = true;
    before(&mut driven.player);
    drop(cmd_tx);
    driven.player.run();
    (driven, muted)
}

/// A seek holds the same mute until it is answered. If the toggle lifts it first, the ring plays
/// the old position.
#[test]
fn the_volume_toggle_leaves_a_seek_muted() {
    let (_driven, muted) = lifting_the_toggle_mute(|player| player.handle_seek(30.0));
    assert!(muted.load(Relaxed), "audible with a seek in flight");
}

/// The mute froze the played count. If the drain check counts that time, a track in its tail ends
/// with the ring full.
#[test]
fn lifting_the_volume_toggle_mute_does_not_end_the_track() {
    let (driven, muted) = lifting_the_toggle_mute(|player| {
        player.pending_complete = true;
        player.played_samples.store(100, Relaxed);
        held_count(player, 100);
    });
    assert!(!muted.load(Relaxed), "the toggle's mute stayed");
    assert!(driven.player.has_track, "the track ended");
}

/// Synced, the session holds the level and the software gain stays full. Exclusive leaves the
/// session behind: were the sync turned off there, shared output would come back at full scale.
#[cfg(target_os = "windows")]
#[test]
fn leaving_a_synced_session_puts_its_level_back_in_software() {
    let mut h = crate::player::thread::harness::harness();
    h.player.volume.store(1.0f32.to_bits(), Relaxed);
    h.player.last_volume.store(0.1f32.to_bits(), Relaxed);

    h.player.drop_volume_sync();
    h.player.handle_set_volume_sync(false);

    assert_eq!(f32::from_bits(h.player.volume.load(Relaxed)), 0.1);
}
