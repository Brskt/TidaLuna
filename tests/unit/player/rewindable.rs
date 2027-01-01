//! Tests for `src/player/rewindable.rs`, attached to it by `#[path]`: packets only, the fixture's
//! payloads being filler no decoder takes.

use super::rewindable;
use crate::player::buffer::{DownloadFailure, RamBuffer, RamBufferWriter};
use crate::player::dash_fixture::{Durations, dash_track};
use crate::player::packet_failure::{PacketFailure, classify_packet_failure};
use std::time::{Duration, Instant};
use symphonia::core::errors::Result;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, SeekedTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::units::{Time, Timestamp};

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

/// The refused seek drops what the reader had pending: past the held bytes, the next read says
/// the connection is gone, not that the file is unreadable.
#[test]
fn a_download_lost_during_a_refused_seek_still_reads_as_the_network() {
    // A shorter track would sit whole in the read-ahead and hide the loss.
    let data = dash_track(&[1000; 4], Durations::PerSample);
    let (source, writer) = RamBuffer::new_for_test(data.len() as u64);
    writer.write_counted(&data[..data.len() / 2]);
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

/// A verbatim mono FLAC of `frames` blocks of 4096 samples, with no seek table.
fn flac_track(frames: u64) -> Vec<u8> {
    fn crc(bytes: &[u8], width: u32, poly: u32) -> u32 {
        let top = 1 << (width - 1);
        let step = |mut crc: u32, byte: &u8| {
            crc ^= u32::from(*byte) << (width - 8);
            for _ in 0..8 {
                crc = if crc & top != 0 {
                    (crc << 1) ^ poly
                } else {
                    crc << 1
                };
            }
            crc & (top | (top - 1))
        };
        bytes.iter().fold(0, step)
    }
    let mut out = b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0".to_vec();
    // 44.1 kHz, one channel, 16 bits, the total sample count.
    out.extend(((44_100u64 << 44) | (15 << 36) | (frames * 4096)).to_be_bytes());
    out.extend([0; 16]);
    for n in 0..frames {
        let start = out.len();
        out.extend([0xFF, 0xF8, 0xC9, 0x08, n as u8]);
        out.push(crc(&out[start..], 8, 0x07) as u8);
        out.push(0x02);
        out.extend(std::iter::repeat_n([0x12, 0x34], 4096).flatten());
        let tail = crc(&out[start..], 16, 0x8005) as u16;
        out.extend(tail.to_be_bytes());
    }
    out
}

const BLOCKS: u64 = 100;

/// A decoder's reader over a download that lost its host with `held` blocks landed.
fn cut_off(file: &[u8], held: u64) -> (RamBuffer, RamBufferWriter, Box<dyn FormatReader>) {
    let (buffer, writer) = RamBuffer::new_for_test(file.len() as u64);
    writer.write_counted(&file[..file.len() * held as usize / BLOCKS as usize]);
    let source = buffer.with_reader_cancel(Default::default());
    let reader = open_over(&source);
    writer.set_retrying(true);
    (source, writer, reader)
}

/// The block `reader` lands on for `block`, and what it asked the download for on the way. The
/// download answers each request as soon as it is made.
fn land(
    mut reader: Box<dyn FormatReader>,
    file: &[u8],
    writer: &RamBufferWriter,
    block: u64,
) -> (u64, Vec<u64>) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let to = SeekTo::Timestamp {
            ts: Timestamp::new((block * 4096) as i64),
            track_id: 0,
        };
        let _ = tx.send(reader.seek(SeekMode::Coarse, to).map(|s| s.actual_ts.get()));
    });
    let mut asked = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(seeked) = rx.recv_timeout(Duration::from_millis(1)) {
            return (
                seeked.expect("the block is in the track") as u64 / 4096,
                asked,
            );
        }
        if let Some(target) = writer.take_restart_target() {
            asked.push(target);
            writer.reset_for_range(target);
            writer.write_counted(&file[target as usize..]);
        }
        assert!(
            Instant::now() < deadline,
            "the seek never landed: {asked:?}"
        );
    }
}

/// With no seek table the jump probes the middle of the file, past the held bytes: they are
/// scanned instead.
#[test]
fn a_seek_into_the_held_bytes_needs_no_network() {
    let file = flac_track(BLOCKS);
    let (_source, writer, reader) = cut_off(&file, 40);
    assert_eq!(land(reader, &file, &writer, 10), (10, vec![]));
}

/// An earlier far seek left blocks 50 to 69 in a window, which starts inside a frame as a restart
/// does. A seek back into it is found there, also once a later seek with no answer moved the
/// stream on. A target the window does not hold is asked for.
#[test]
fn a_seek_back_into_a_held_window_needs_no_network() {
    let file = flac_track(BLOCKS);
    let frame = (file.len() - 42) / BLOCKS as usize;
    let (from, to) = (42 + 49 * frame + 17, 42 + 70 * frame);
    for moved_on in [false, true] {
        for (block, held) in [(60, true), (10, true), (45, false), (80, false)] {
            let (source, writer, reader) = cut_off(&file, 20);
            writer.reset_for_range(from as u64);
            writer.write_counted(&file[from..to]);
            if moved_on {
                writer.await_range(file.len() as u64 * 9 / 10);
            }
            let (landed, asked) = land(reader, &file, &writer, block);
            let row = format!("block {block}, moved on: {moved_on}, asked {asked:?}");
            assert_eq!((landed, asked.is_empty()), (block, held), "{row}");
            source.cancel();
        }
    }
}

/// A reader that found its target by scanning is an ordinary one again: it waits past the held
/// bytes, and seeks back.
#[test]
fn a_scanned_reader_reads_on_and_seeks_back() {
    let file = flac_track(BLOCKS);
    let (source, writer, mut reader) = cut_off(&file, 40);
    let to = |block: u64| SeekTo::Timestamp {
        ts: Timestamp::new((block * 4096) as i64),
        track_id: 0,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        reader.seek(SeekMode::Coarse, to(10)).expect("held");
        let mut read = 0;
        while let Ok(Some(_)) = reader.next_packet() {
            read += 1;
        }
        let back = reader.seek(SeekMode::Coarse, to(5)).is_ok();
        let _ = tx.send((read, back));
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !source.is_stalled() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    writer.write_counted(&file[file.len() * 40 / BLOCKS as usize..]);
    writer.set_retrying(false);
    writer.finish();
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok((90, true)));
}

/// `file` with a seek table of a point per block, as an encoder may write one over a quiet start.
fn with_seek_table(file: &[u8]) -> Vec<u8> {
    let frame = (file.len() as u64 - 42) / BLOCKS;
    let mut out = file[..42].to_vec();
    // STREAMINFO is not the last block any more; the table is.
    out[4] = 0;
    out.extend(((3u32 | 0x80) << 24 | (BLOCKS as u32 * 18)).to_be_bytes());
    for n in 0..BLOCKS {
        out.extend((n * 4096).to_be_bytes());
        out.extend((n * frame).to_be_bytes());
        out.extend(4096u16.to_be_bytes());
    }
    out.extend(&file[42..]);
    out
}

/// A seek that lands exactly on a frame leaves the parser at the old place: it took every frame up
/// to there for one packet, and played on from where the listener was.
#[test]
fn a_seek_back_onto_a_point_of_the_seek_table_reads_on_from_there() {
    let source = RamBuffer::from_complete(with_seek_table(&flac_track(BLOCKS)));
    let mut reader = open_over(&source);
    starts(&mut *reader, 50);

    seek(&mut *reader, 0.0).expect("the start is in the track");

    assert_eq!(starts(&mut *reader, 3), [0, 4096, 8192]);
}
