//! A reader that outlives the end of an MP4. Symphonia's `isomp4` reader is dead once it has read
//! to the end of its source, by playing there or, when fragmented, by a seek past it: a later
//! seek may succeed, and no packet follows. A fresh reader takes over on the same bytes.

use crate::player::buffer::RamBuffer;
use std::io::{Read, Seek, SeekFrom};
use symphonia::core::errors::{Error, Result};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::FORMAT_ID_ISOMP4;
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

/// `reader` as it is, except an MP4 one, which gets reopened over `source` when spent. `source`
/// carries the same per-reader cancel as the reader it stands in for.
pub(crate) fn rewindable(
    reader: Box<dyn FormatReader>,
    source: &RamBuffer,
) -> Box<dyn FormatReader> {
    if reader.format_info().format != FORMAT_ID_ISOMP4 {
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
    fn open(&self) -> Result<Box<dyn FormatReader>> {
        let mut source = self.source.clone();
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
        let mut fresh = self.open()?;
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
        if self.ended {
            self.inner = self.open()?;
        }
        match self.inner.seek(mode, to) {
            Ok(seeked) => {
                self.next = Some((seeked.track_id, seeked.actual_ts));
                self.ended = false;
                self.lost = None;
                Ok(seeked)
            }
            Err(refusal) => {
                if !self.ended {
                    self.lost = self.return_to_next(mode).err();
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
