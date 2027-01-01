//! A reader that outlives the end of an MP4. Symphonia's `isomp4` reader is dead once it has read
//! to the end of its source, by playing there or, when fragmented, by a seek past it: a later
//! seek may succeed, and no packet follows. A fresh reader takes over on the same bytes, for a
//! FLAC too: a seek cut short leaves it between two packets, and one that goes back may not move
//! it at all.

use crate::player::buffer::{RamBuffer, ReadStop};
use crate::player::packet_failure::{PacketFailure, classify_packet_failure};
use std::io::{Read, Seek, SeekFrom};
use symphonia::core::errors::{Error, Result, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{FORMAT_ID_FLAC, FORMAT_ID_ISOMP4};
use symphonia::core::formats::{
    Attachment, FormatInfo, FormatReader, MediaInfo, SeekMode, SeekTo, SeekedTo, Track,
};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{ChapterGroup, Metadata};
use symphonia::core::packet::Packet;
use symphonia::core::units::Timestamp;

struct Rewindable {
    inner: Box<dyn FormatReader>,
    source: RamBuffer,
    /// The track and timestamp the next packet starts at; `None` at the start.
    next: Option<(u32, Timestamp)>,
    ended: bool,
    /// The error that kept a fresh reader from taking over, returned by the next read that fails.
    lost: Option<Error>,
}

/// `reader` as it is, except an MP4 or FLAC one, which [`Rewindable`] reopens over `source` at need.
/// `source` carries the same per-reader cancel as the reader it stands in for.
pub(crate) fn rewindable(
    reader: Box<dyn FormatReader>,
    source: &RamBuffer,
) -> Box<dyn FormatReader> {
    if ![FORMAT_ID_ISOMP4, FORMAT_ID_FLAC].contains(&reader.format_info().format) {
        return reader;
    }
    Box::new(Rewindable {
        inner: reader,
        source: source.clone(),
        next: None,
        ended: false,
        lost: None,
    })
}

impl Rewindable {
    fn open(mut source: RamBuffer) -> Result<Box<dyn FormatReader>> {
        // The probe swallows read errors. Reading one byte first keeps the error of a stop, or of
        // a download lost before any byte.
        source.seek(SeekFrom::Start(0))?;
        source.read_exact(&mut [0])?;
        source.seek(SeekFrom::Start(0))?;
        let mss = MediaSourceStream::new(Box::new(source), Default::default());
        symphonia::default::get_probe().probe(
            &Hint::new(),
            mss,
            Default::default(),
            Default::default(),
        )
    }

    /// A refused seek may have read to the end: a fresh reader goes back to where this one stood.
    /// It takes over only once there: a failure on the way would replay the track from the start.
    fn return_to_next(&mut self, mode: SeekMode) -> Result<()> {
        if let Some((track_id, ts)) = self.next
            && self
                .scan(mode, &SeekTo::Timestamp { ts, track_id })
                .is_some()
        {
            return Ok(());
        }
        let mut fresh = Self::open(self.source.clone())?;
        if let Some((track_id, ts)) = self.next {
            match fresh.seek(mode, SeekTo::Timestamp { ts, track_id }) {
                Ok(_) => {}
                // No packet starts there: it stood at the end.
                Err(Error::SeekError(_)) => self.ended = true,
                Err(e) => return Err(e),
            }
        }
        self.inner = fresh;
        Ok(())
    }

    /// With the host lost, a FLAC target is first looked for in the held bytes: its bisection
    /// may probe past them. A target that is not there is jumped to.
    fn scan(&mut self, mode: SeekMode, to: &SeekTo) -> Option<SeekedTo> {
        if !self.source.lost_host() || self.inner.format_info().format != FORMAT_ID_FLAC {
            return None;
        }
        // The head first: a target it holds is never looked for across a gap.
        let windows = self.source.window_starts().into_iter().map(Some);
        let (scan, seeked) = std::iter::once(None).chain(windows).find_map(|start| {
            let to = match *to {
                SeekTo::Time { time, track_id } => SeekTo::Time { time, track_id },
                SeekTo::Timestamp { ts, track_id } => SeekTo::Timestamp { ts, track_id },
            };
            let source = self.source.scanning();
            let mut scan = Self::open(source.clone()).ok()?;
            if let Some(start) = start {
                source.scan_from(start);
            }
            let seeked = scan.seek(mode, to).ok()?;
            source.wait_again();
            Some((scan, seeked))
        })?;
        self.inner = scan;
        Some(seeked)
    }

    /// The refusal, kept for the next read when the download failed and this reader was never
    /// placed: the fresh one stands at 0, which is not where the listener is.
    fn stranded(&self, refusal: &Error) -> Option<Error> {
        let Error::IoError(io) = refusal else {
            return None;
        };
        let lost =
            self.source.has_failed() || classify_packet_failure(refusal) == PacketFailure::Network;
        (self.next.is_none() && lost && ReadStop::from_io(io).is_none())
            .then(|| Error::IoError(std::io::Error::new(io.kind(), io.to_string())))
    }

    /// Where `to` falls in a FLAC track, `None` for another format.
    fn flac_target(&self, to: &SeekTo) -> Option<Timestamp> {
        let flac = self.inner.format_info().format == FORMAT_ID_FLAC;
        let track = self.inner.tracks().first().filter(|_| flac)?;
        match *to {
            SeekTo::Timestamp { ts, .. } => Some(ts),
            SeekTo::Time { time, .. } => track.time_base.and_then(|tb| tb.calc_timestamp(time)),
        }
    }

    /// Whether `to` is exactly the end of a FLAC track, where no frame starts.
    fn at_end(&self, to: &SeekTo) -> bool {
        let ts = self
            .flac_target(to)
            .and_then(|ts| u64::try_from(ts.get()).ok());
        ts.is_some()
            && ts
                == self
                    .inner
                    .tracks()
                    .first()
                    .and_then(|track| track.num_frames)
    }

    /// Whether `to` is behind the next packet of a FLAC track. A seek that lands exactly on a frame,
    /// on a point of the seek table for one, leaves Symphonia's parser at the number of the last
    /// frame it read: it takes no lower one for a frame, and reads on from the old place.
    fn goes_back(&self, to: &SeekTo) -> bool {
        let next = self.next.map(|(_, ts)| ts);
        self.flac_target(to)
            .zip(next)
            .is_some_and(|(to, next)| to < next)
    }
}

impl FormatReader for Rewindable {
    fn format_info(&self) -> &FormatInfo {
        self.inner.format_info()
    }

    fn media_info(&self) -> &MediaInfo {
        self.inner.media_info()
    }

    fn attachments(&self) -> &[Attachment] {
        self.inner.attachments()
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.inner.chapters()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.inner.metadata()
    }

    fn tracks(&self) -> &[Track] {
        self.inner.tracks()
    }

    fn seek(&mut self, mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        // Refused with the reader ended: the next read is the end of the track.
        if self.at_end(&to) {
            self.ended = true;
            return Err(Error::SeekError(SeekErrorKind::OutOfRange));
        }
        if self.ended || self.goes_back(&to) {
            self.inner = Self::open(self.source.clone())?;
        }
        let sought = match self.scan(mode, &to) {
            Some(seeked) => Ok(seeked),
            None => self.inner.seek(mode, to),
        };
        match sought {
            Ok(seeked) => {
                self.next = Some((seeked.track_id, seeked.actual_ts));
                self.ended = false;
                self.lost = None;
                Ok(seeked)
            }
            Err(refusal) => {
                if !self.ended {
                    let lost = self.return_to_next(mode).err();
                    self.lost = self.stranded(&refusal).or(lost);
                }
                Err(refusal)
            }
        }
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        // A reader reopened for a refused seek stands at 0, not at the end.
        if self.ended {
            return Ok(None);
        }
        // Never placed: a packet of the fresh reader would be the start of the track.
        if self.next.is_none()
            && let Some(lost) = self.lost.take()
        {
            return Err(lost);
        }
        let packet = self
            .inner
            .next_packet()
            .map_err(|e| self.lost.take().unwrap_or(e))?;
        match &packet {
            Some(p) => self.next = Some((p.track_id, p.pts.saturating_add(p.dur))),
            None => self.ended = true,
        }
        Ok(packet)
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.inner.into_inner()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/player/rewindable.rs"]
mod tests;
