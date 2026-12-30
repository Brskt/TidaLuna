//! Tests for `src/player/decode_feed.rs`, attached to it by `#[path]`: the shared loop driven
//! through a fake sink over a WAV source, no device involved.

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::AudioCodecParameters;

use super::{Closed, Feed, FeedSink, run};
use crate::player::buffer::{DownloadFailure, RamBuffer, RamBufferWriter};
use crate::player::dash_fixture::{Durations, dash_track, seconds};
use crate::player::packet_failure::PacketFailure;
use crate::player::seek_request::SeekRequest;
use crate::player::thread::wav_fixture::wav_s16_mono;

const RATE: u32 = 44_100;
const FRAMES: usize = 4_410;

/// What the loop sent, reduced to what these tests read.
#[derive(Debug, PartialEq)]
enum Seen {
    StartStream {
        sample_rate: u32,
        channels: u32,
        duration_secs: f64,
        start_secs: f64,
    },
    Pcm,
    HoldForSeek,
    ResetForSeek {
        gen_id: u32,
        start_secs: f64,
    },
    SeekFailed {
        gen_id: u32,
    },
    EndStream,
    Failed {
        error: String,
        cause: PacketFailure,
    },
}

/// With a writer, the download is lost as `StartStream` goes out, ahead of the initial seek.
struct FakeSink(mpsc::Sender<Seen>, Option<RamBufferWriter>);

impl FeedSink for FakeSink {
    const TAG: &'static str = "[TEST]";

    fn stream_id(&self) -> u32 {
        1
    }

    fn adopt_format(&mut self, _params: &AudioCodecParameters) {}

    fn units_per_sample(&self) -> u64 {
        1
    }

    fn send(&self, feed: Feed) -> Result<(), Closed> {
        if matches!(feed, Feed::StartStream { .. })
            && let Some(writer) = &self.1
        {
            writer.finish_with_error(DownloadFailure::Source, "gone".into());
        }
        let seen = match feed {
            Feed::StartupFailed { error, cause } | Feed::DecodeFailed { error, cause } => {
                Seen::Failed { error, cause }
            }
            Feed::StartStream {
                sample_rate,
                channels,
                duration_secs,
                start_secs,
            } => Seen::StartStream {
                sample_rate,
                channels,
                duration_secs,
                start_secs,
            },
            Feed::HoldForSeek => Seen::HoldForSeek,
            Feed::ResetForSeek { gen_id, start_secs } => Seen::ResetForSeek { gen_id, start_secs },
            Feed::SeekFailed { gen_id } => Seen::SeekFailed { gen_id },
            Feed::EndStream => Seen::EndStream,
        };
        self.0.send(seen).map_err(|_| Closed)
    }

    fn push(&mut self, decoded: GenericAudioBufferRef<'_>) -> Result<u64, Closed> {
        let mut samples: Vec<i32> = Vec::new();
        decoded.copy_to_vec_interleaved::<i32>(&mut samples);
        if !samples.is_empty() {
            self.0.send(Seen::Pcm).map_err(|_| Closed)?;
        }
        Ok(samples.len() as u64)
    }
}

/// The loop on its own thread, as the engines spawn it, over a short complete WAV.
struct Feeding {
    seen: mpsc::Receiver<Seen>,
    seek_tx: mpsc::Sender<SeekRequest>,
    thread: JoinHandle<Result<(), String>>,
}

impl Feeding {
    fn start() -> Self {
        Self::over(wav_s16_mono(RATE, &[0; FRAMES]))
    }

    fn over(source: Vec<u8>) -> Self {
        Self::opening(source, None)
    }

    fn opening(source: Vec<u8>, seek_to: Option<f64>) -> Self {
        let (seen_tx, seen) = mpsc::channel();
        let (seek_tx, seek_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let reader = RamBuffer::from_complete(source);
            let whole = reader.clone();
            run(
                FakeSink(seen_tx, None),
                Box::new(reader),
                &whole,
                &AtomicBool::new(false),
                seek_to,
                0,
                &seek_rx,
                &AtomicU64::new(0),
            )
        });
        Self {
            seen,
            seek_tx,
            thread,
        }
    }

    /// The next event other than PCM and a seek's hold, with the count of PCM pushes before it.
    fn next(&self) -> (Seen, usize) {
        let mut pcm = 0;
        loop {
            match self.seen.recv_timeout(Duration::from_secs(10)) {
                Ok(Seen::Pcm) => pcm += 1,
                Ok(Seen::HoldForSeek) => {}
                Ok(Seen::Failed { error, cause }) => panic!("the loop failed ({cause:?}): {error}"),
                Ok(seen) => return (seen, pcm),
                Err(e) => panic!("the loop went silent after {pcm} PCM pushes: {e}"),
            }
        }
    }

    /// The stream opens at 0 with the source's own format, whatever seek is to follow.
    fn assert_started(&self) {
        let (seen, pcm) = self.next();
        let Seen::StartStream {
            sample_rate,
            channels,
            duration_secs,
            start_secs,
        } = seen
        else {
            panic!("the loop opened with {seen:?}");
        };
        assert_eq!((sample_rate, channels, start_secs, pcm), (RATE, 1, 0.0, 0));
        let expected = FRAMES as f64 / RATE as f64;
        assert!(
            (duration_secs - expected).abs() < 1e-6,
            "duration {duration_secs}s, expected {expected}s"
        );
    }

    /// Hangs up the seek channel, the parked loop's only exit, and joins it.
    fn finish(self) {
        drop(self.seek_tx);
        let result = self.thread.join().expect("the loop panicked");
        assert_eq!(result, Ok(()), "a hung-up seek channel is no failure");
    }
}

/// The loop parks on the seek channel at EOF instead of returning: a cached source decodes far
/// ahead of playback, and a returned loop would leave the rest of the track unseekable.
#[test]
fn a_seek_after_eof_plays_the_stream_again() {
    let feeding = Feeding::start();
    feeding.assert_started();
    let (end, played) = feeding.next();
    assert_eq!(end, Seen::EndStream);
    assert!(played > 0, "the source decoded to nothing");

    feeding
        .seek_tx
        .send(SeekRequest {
            secs: 0.0,
            gen_id: 7,
        })
        .unwrap();
    assert_eq!(
        feeding.next(),
        (
            Seen::ResetForSeek {
                gen_id: 7,
                start_secs: 0.0
            },
            0
        )
    );
    let (end, replayed) = feeding.next();
    assert_eq!(end, Seen::EndStream, "the seek did not re-end the stream");
    assert_eq!(replayed, played, "the seek did not decode the track again");
    feeding.finish();
}

/// A target `Time` cannot represent is refused with the seek's own id: dropped without a
/// reply, the player would wait on that seek forever.
#[test]
fn an_out_of_range_seek_is_refused_not_dropped() {
    let feeding = Feeding::start();
    feeding.assert_started();
    assert_eq!(feeding.next().0, Seen::EndStream);

    feeding
        .seek_tx
        .send(SeekRequest {
            secs: f64::MAX,
            gen_id: 9,
        })
        .unwrap();
    assert_eq!(feeding.next(), (Seen::SeekFailed { gen_id: 9 }, 0));
    assert_eq!(
        feeding.next(),
        (Seen::EndStream, 0),
        "the refusal must leave the loop parked"
    );
    feeding.finish();
}

/// The fixture's payloads decode to no sample: only the events tell.
#[test]
fn a_seek_back_after_the_end_of_an_mp4_does_not_fail_the_track() {
    let feeding = Feeding::over(dash_track(&[4, 4], Durations::PerSample));
    assert!(matches!(feeding.next().0, Seen::StartStream { .. }));
    assert_eq!(feeding.next().0, Seen::EndStream);

    let seek = SeekRequest {
        secs: 0.0,
        gen_id: 1,
    };
    feeding.seek_tx.send(seek).unwrap();
    assert!(matches!(feeding.next().0, Seen::ResetForSeek { .. }));
    assert_eq!(feeding.next().0, Seen::EndStream);
    feeding.finish();
}

/// An initial seek the source refuses is answered, not run again before every packet.
#[test]
fn an_initial_seek_past_the_end_is_refused() {
    let feeding = Feeding::opening(wav_s16_mono(RATE, &[0; FRAMES]), Some(500.0));
    feeding.assert_started();
    assert_eq!(feeding.next(), (Seen::SeekFailed { gen_id: 0 }, 0));
    let (end, played) = feeding.next();
    assert_eq!(end, Seen::EndStream);
    assert!(played > 0, "the track did not play after the refusal");
    feeding.finish();
}

/// A lost download says nothing about the target. Refusing the seek would erase the stored resume
/// position.
#[test]
fn a_download_lost_before_the_initial_seek_refuses_nothing() {
    // A shorter track would sit whole in the read-ahead and hide the loss.
    let data = dash_track(&[1000; 4], Durations::PerSample);
    let (source, writer) = RamBuffer::new_for_test(data.len() as u64);
    writer.write_counted(&data[..data.len() / 2]);
    let (seen_tx, seen) = mpsc::channel();
    let (_, seek_rx) = mpsc::channel();
    let whole = source.clone();
    let result = run(
        FakeSink(seen_tx, Some(writer)),
        Box::new(source),
        &whole,
        &AtomicBool::new(false),
        Some(seconds(&[2500])),
        0,
        &seek_rx,
        &AtomicU64::new(0),
    );
    assert!(result.is_err(), "the decode survived the lost download");
    assert!(
        !seen
            .iter()
            .any(|event| event == Seen::SeekFailed { gen_id: 0 })
    );
}
