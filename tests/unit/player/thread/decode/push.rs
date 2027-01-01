//! Tests for `src/player/thread/decode/push.rs`, attached to it by `#[path]`. `push_samples` takes
//! a ring producer and a channel, both of which a test can build: the contract that failed
//! once is checkable without a device or a media stream. `push_until_settled` takes its seek
//! as a closure for the same reason, which is what lets these tests state what a refused seek
//! owes without a container to demux.

use super::{DecodeCommand, PushOutcome, PushRun, SeekOutcome, push_samples, push_until_settled};
use crate::player::thread::decode::tests::ring;
use crate::player::thread::seek_epoch::SeekEpoch;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn a_resume_does_not_interrupt_a_push() {
    let (mut producer, consumer) = ring(64);
    let (tx, rx) = mpsc::channel();
    tx.send(DecodeCommand::Resume).unwrap();
    let counted = AtomicU64::new(0);
    let mut logged = true;

    // Samples only flow while the decoder runs; a resume arriving mid-push asks for
    // nothing, and absorbing it keeps the caller from a decision with no content.
    assert!(matches!(
        push_samples(
            &[0.5f32; 8],
            &mut producer,
            &SeekEpoch::default(),
            &rx,
            &counted,
            &mut logged
        ),
        PushOutcome::Drained
    ));
    assert_eq!(consumer.slots(), 8, "a resume cost the push its samples");
}

/// A push after a seek waits until the callback adopted it: audio landing before that drain
/// would be thrown away with the old position's.
#[test]
fn a_push_after_a_seek_waits_for_the_callback_to_adopt_it() {
    let (mut producer, consumer) = ring(64);
    let (_tx, rx) = mpsc::channel::<DecodeCommand>();
    let epoch = Arc::new(SeekEpoch::default());
    epoch.bump();
    let pusher = {
        let epoch = Arc::clone(&epoch);
        std::thread::spawn(move || {
            let counted = AtomicU64::new(0);
            let mut logged = true;
            let outcome = push_samples(
                &[0.5f32; 8],
                &mut producer,
                &epoch,
                &rx,
                &counted,
                &mut logged,
            );
            (outcome, producer)
        })
    };

    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(consumer.slots(), 0, "the push ran ahead of the drain");
    let generation = epoch.pending().expect("the bump is pending");
    epoch.adopt(generation);
    let (outcome, _producer) = pusher.join().unwrap();
    assert!(matches!(outcome, PushOutcome::Drained));
    assert_eq!(consumer.slots(), 8, "the adopted push lost samples");
}

#[test]
fn a_pause_hands_back_only_what_the_ring_did_not_take() {
    // The per-packet push had nowhere to put this remainder: a pause landing mid-packet
    // dropped it while the reader had already moved past the packet. An ordinary pause left
    // the track short by up to one packet of audio.
    let (mut producer, consumer) = ring(4);
    let (tx, rx) = mpsc::channel();
    let counted = AtomicU64::new(0);
    let mut logged = true;
    let samples: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];

    // Nothing reads the ring: the push stops at slot 4 whatever the pause's timing.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = tx.send(DecodeCommand::Pause);
    });

    match push_until_settled(
        &samples,
        &mut producer,
        &SeekEpoch::default(),
        &rx,
        &counted,
        &mut logged,
        |_, _| SeekOutcome::Moved,
    ) {
        PushRun::Paused(rest) => assert_eq!(
            rest,
            vec![5.0, 6.0, 7.0, 8.0],
            "the samples the ring never took were not handed back"
        ),
        _ => panic!("the pause did not reach the caller"),
    }
    assert_eq!(
        consumer.slots(),
        4,
        "the samples that did land were replayed or lost"
    );
}

#[test]
fn a_refused_seek_resumes_where_the_push_stopped() {
    // A refusal leaves the reader on these samples, and they are still the ones owed: the run
    // carries on instead of reporting an interruption its caller would drop them on. Advancing
    // by the reported count is what keeps the retry from re-sending what already reached the
    // ring; a track that repeats four samples is as wrong as one that drops them.
    let (mut producer, mut consumer) = ring(4);
    let (tx, rx) = mpsc::channel();
    let counted = AtomicU64::new(0);
    let mut logged = true;
    let samples: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
    let mut received: Vec<f32> = Vec::new();
    let mut seeks = 0;

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = tx.send(DecodeCommand::Seek(3.0, 1));
    });

    // The ring is full when the seek lands; the refusal is paired with a reader that
    // empties it, which is what the output is doing while a seek is refused.
    let run = push_until_settled(
        &samples,
        &mut producer,
        &SeekEpoch::default(),
        &rx,
        &counted,
        &mut logged,
        |_, _| {
            seeks += 1;
            while let Ok(s) = consumer.pop() {
                received.push(s);
            }
            SeekOutcome::Refused
        },
    );

    while let Ok(s) = consumer.pop() {
        received.push(s);
    }
    assert!(matches!(run, PushRun::Drained));
    assert_eq!(seeks, 1, "the seek was never attempted");
    assert_eq!(
        received, samples,
        "the retry replayed or skipped part of the buffer"
    );
}

#[test]
fn a_moved_seek_abandons_what_is_left() {
    let (mut producer, consumer) = ring(4);
    let (tx, rx) = mpsc::channel();
    let counted = AtomicU64::new(0);
    let mut logged = true;
    let samples: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = tx.send(DecodeCommand::Seek(3.0, 1));
    });

    // Past a seek that landed, these samples are the position the reader left; pushing them
    // on would splice the old position into the new one.
    let run = push_until_settled(
        &samples,
        &mut producer,
        &SeekEpoch::default(),
        &rx,
        &counted,
        &mut logged,
        |_, _| SeekOutcome::Moved,
    );

    assert!(matches!(run, PushRun::Moved));
    assert_eq!(consumer.slots(), 4, "the run kept pushing past the seek");
}

#[test]
fn a_stop_ends_the_run() {
    let (mut producer, _consumer) = ring(64);
    let (tx, rx) = mpsc::channel();
    tx.send(DecodeCommand::Stop).unwrap();
    let counted = AtomicU64::new(0);
    let mut logged = true;

    assert!(matches!(
        push_until_settled(
            &[0.5f32; 8],
            &mut producer,
            &SeekEpoch::default(),
            &rx,
            &counted,
            &mut logged,
            |_, _| SeekOutcome::Moved
        ),
        PushRun::Stopped
    ));
}
