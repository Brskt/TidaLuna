//! The seek generation the decoder bumps and the cpal callback adopts. Post-seek audio waits for
//! the adoption: the drain the callback runs at a new generation only ever meets the audio
//! decoded before that seek.

use std::sync::atomic::{
    AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};

#[derive(Debug, Default)]
pub(in crate::player::thread) struct SeekEpoch {
    bumped: AtomicU32,
    adopted: AtomicU32,
}

impl SeekEpoch {
    /// Decoder, once a seek moved the source. Release: a callback that sees this bump also sees
    /// every push made before it; its drain takes all of them.
    pub fn bump(&self) {
        self.bumped.fetch_add(1, Release);
    }

    /// Callback: the generation to adopt, when a bump is not adopted yet.
    pub fn pending(&self) -> Option<u32> {
        let bumped = self.bumped.load(Acquire);
        (bumped != self.adopted.load(Relaxed)).then_some(bumped)
    }

    /// Callback, once the ring is drained: the decoder may push this generation's audio.
    pub fn adopt(&self, generation: u32) {
        self.adopted.store(generation, Release);
    }

    /// Decoder: whether every bump is adopted (nothing it pushes now can meet a drain).
    pub fn caught_up(&self) -> bool {
        self.adopted.load(Acquire) == self.bumped.load(Relaxed)
    }
}
