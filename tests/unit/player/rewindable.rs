//! Tests for `src/player/rewindable.rs`, attached to it by `#[path]`: packets only, the fixture's
//! payloads being filler no decoder takes.

use super::rewindable;
use crate::player::buffer::{DownloadFailure, RamBuffer};
use crate::player::dash_fixture::{Durations, dash_track};
use crate::player::packet_failure::{PacketFailure, classify_packet_failure};
use symphonia::core::errors::Result;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, SeekedTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::units::Time;

fn open() -> Box<dyn FormatReader> {
    open_over(&RamBuffer::from_complete(dash_track(
        &[4, 4],
        Durations::PerSample,
    )))
}

fn open_over(source: &RamBuffer) -> Box<dyn FormatReader> {
    let mss = MediaSourceStream::new(Box::new(source.clone()), Default::default());
    let reader = symphonia::default::get_probe()
        .probe(&Hint::new(), mss, Default::default(), Default::default())
        .expect("the fixture is an MP4");
    rewindable(reader, source)
}

fn seek(reader: &mut dyn FormatReader, secs: f64) -> Result<SeekedTo> {
    let time = Time::try_from_secs_f64(secs).unwrap();
    let to = SeekTo::Time {
        time,
        track_id: None,
    };
    reader.seek(SeekMode::Coarse, to)
}

/// The start of each of the next `most` packets, fewer when the track ends first.
fn starts(reader: &mut dyn FormatReader, most: usize) -> Vec<i64> {
    let next = || reader.next_packet().expect("the reader is dead");
    std::iter::from_fn(next)
        .take(most)
        .map(|packet| packet.pts.get())
        .collect()
}

#[test]
fn a_seek_back_after_the_end_reads_every_packet_again() {
    let mut reader = open();
    let all = starts(&mut *reader, usize::MAX);
    assert_eq!(all.len(), 8);

    assert!(seek(&mut *reader, 500.0).is_err());
    assert!(starts(&mut *reader, usize::MAX).is_empty(), "it had ended");
    seek(&mut *reader, 0.0).expect("the start is in the track");
    assert_eq!(starts(&mut *reader, usize::MAX), all);
}

/// A seek past the end reads to the end before it is refused. Once every packet is read, none
/// starts where the reader stood.
#[test]
fn a_refused_seek_leaves_the_reader_where_it_stood() {
    let all = starts(&mut *open(), usize::MAX);
    for read in [0, 3, all.len()] {
        let mut reader = open();
        let mut seen = starts(&mut *reader, read);
        assert!(seek(&mut *reader, 500.0).is_err());
        seen.extend(starts(&mut *reader, usize::MAX));
        assert_eq!(seen, all, "refused after {read} packets");
    }
}

/// The refused seek drops what the reader had pending, and no fresh one opens over a lost
/// download: the next read says the connection is gone, not that the file is unreadable.
#[test]
fn a_download_lost_during_a_refused_seek_still_reads_as_the_network() {
    // A shorter track would sit whole in the read-ahead and hide the loss.
    let data = dash_track(&[1000; 4], Durations::PerSample);
    let (source, writer) = RamBuffer::new_for_test(data.len() as u64);
    writer.write_counted(&data);
    let mut reader = open_over(&source);
    assert_eq!(starts(&mut *reader, 1), [0]);

    writer.finish_with_error(DownloadFailure::Network, "gone".into());
    assert!(seek(&mut *reader, 500.0).is_err());
    let failure = loop {
        match reader.next_packet() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the lost download read as the end of the track"),
            Err(e) => break e,
        }
    };
    assert_eq!(classify_packet_failure(&failure), PacketFailure::Network);
}
