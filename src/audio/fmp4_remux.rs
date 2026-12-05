//! A downloaded DASH track, as TIDAL serves it (an init segment then media segments, which
//! concatenate into a fragmented MP4), rewritten as a progressive MP4: one `moov` describing every
//! sample, as players and taggers expect of a music file.
//!
//! The samples are copied untouched; only the container changes. Neither file is held whole: the
//! source is read by ranges, the output written as it is built.

use crate::util::mp4_samples::SampleBudget;
use shiguredo_mp4::boxes::{EdtsBox, ElstBox, ElstEntry, MoovBox, UnknownBox};
use shiguredo_mp4::demux::{Fmp4FileDemuxer, Input};
use shiguredo_mp4::mux::{Mp4FileMuxer, Mp4FileMuxerOptions, Sample as MuxSample};
use shiguredo_mp4::{BoxSize, BoxType, Decode, Encode, FixedPointNumber};
use std::io::{Read, Seek, SeekFrom, Write};

/// Ten hours of 1024-sample AAC frames at 48 kHz is 1.69 million. Bounds what the `trun` boxes may
/// declare; the byte ceiling alone would let a tiny sample size ask for one entry per byte.
const MAX_TRACK_SAMPLES: usize = 2_000_000;

/// The range a reader asked for, read from `source`: cut at the end of a `len`-byte source, and
/// allocated only for what the source holds. The demuxer's sizes come from the file, which is
/// untrusted.
fn read_range<R: Read + Seek>(
    source: &mut R,
    len: u64,
    position: u64,
    size: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    let available = len.saturating_sub(position);
    let size = size.map_or(available, |size| (size as u64).min(available));
    let mut data = vec![0; usize::try_from(size)?];
    source.seek(SeekFrom::Start(position))?;
    source.read_exact(&mut data)?;
    Ok(data)
}

/// Rewrite the `len`-byte fragmented MP4 in `source` as a progressive MP4 with `moov` at the end,
/// carrying `udta_body` (the tags) when given, into `out`. Refuses a file with more than one track:
/// TIDAL's carry one, and copying a second into the first's sample table would corrupt both.
pub(crate) fn to_progressive<R: Read + Seek>(
    source: &mut R,
    len: u64,
    udta_body: Option<Vec<u8>>,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let priming = source_priming(source, len)?;

    let mut demuxer = Fmp4FileDemuxer::new();
    let mut muxer = Mp4FileMuxer::with_options(Mp4FileMuxerOptions::default())
        .map_err(|e| anyhow::anyhow!("MP4 muxer refused its options: {e}"))?;
    let mut head = muxer.initial_boxes_bytes().to_vec();
    let mut budget = SampleBudget::new("DASH track", MAX_TRACK_SAMPLES, usize::try_from(len)?);
    let mut track_id = None;
    // Where the samples lie in the input, one run per contiguous stretch. They are copied after
    // the loop, once the head they follow is final.
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut samples_end = head.len() as u64;

    loop {
        // Fed the range it asks for, never the whole file: a media segment handed everything from
        // its `moof` to the end of the file reads the following segments as trailing data.
        while let Some(required) = demuxer.required_input() {
            let data = read_range(source, len, required.position, required.size)?;
            demuxer.handle_input(Input {
                position: required.position,
                data: &data,
            });
        }
        let Some(sample) = demuxer
            .next_sample()
            .map_err(|e| anyhow::anyhow!("DASH track is not a readable fragmented MP4: {e}"))?
        else {
            break;
        };
        if *track_id.get_or_insert(sample.track.track_id) != sample.track.track_id {
            anyhow::bail!("DASH track carries more than one track");
        }

        budget.charge(sample.data_size)?;
        let start = sample.data_offset;
        let end = start
            .checked_add(sample.data_size as u64)
            .filter(|end| sample.data_size > 0 && *end <= len)
            .ok_or_else(|| anyhow::anyhow!("DASH sample is empty or lies outside the file"))?;
        match runs.last_mut() {
            Some(run) if run.1 == start => run.1 = end,
            _ => runs.push((start, end)),
        }
        // The muxer records where each sample starts and requires them contiguous, in order.
        let data_offset = samples_end;
        samples_end += sample.data_size as u64;
        muxer
            .append_sample(&MuxSample {
                track_kind: sample.track.kind,
                sample_entry: sample.sample_entry.cloned(),
                keyframe: sample.keyframe,
                timescale: sample.track.timescale,
                duration: sample.duration,
                composition_time_offset: sample.composition_time_offset,
                data_offset,
                data_size: sample.data_size,
            })
            .map_err(|e| anyhow::anyhow!("MP4 muxer refused a sample: {e}"))?;
    }
    if track_id.is_none() {
        anyhow::bail!("DASH track carries no samples");
    }

    let finalized = muxer
        .finalize()
        .map_err(|e| anyhow::anyhow!("MP4 muxer could not finish the file: {e}"))?;
    if finalized.is_faststart_enabled() {
        anyhow::bail!("MP4 muxer placed moov before the samples, which this does not patch");
    }
    // Everything but `moov` lies in front of the samples: it patches the head, never the data.
    for (offset, bytes) in finalized.offset_and_bytes_pairs() {
        if offset == samples_end {
            continue;
        }
        let start = usize::try_from(offset)?;
        let end = start + bytes.len();
        anyhow::ensure!(end <= head.len(), "MP4 muxer wrote past its head");
        head[start..end].copy_from_slice(bytes);
    }

    let mut moov = finalized.moov_box().clone();
    if let Some(media_time) = priming {
        restore_priming(&mut moov, media_time);
    }
    if let Some(body) = udta_body {
        let box_size = u32::try_from(body.len() + 8)
            .map_err(|_| anyhow::anyhow!("tags of {} bytes exceed a 32-bit box", body.len()))?;
        moov.unknown_boxes.push(UnknownBox {
            box_type: BoxType::Normal(*b"udta"),
            box_size: BoxSize::U32(box_size),
            payload: body,
        });
    }
    let moov = moov
        .encode_to_vec()
        .map_err(|e| anyhow::anyhow!("could not encode the moov box: {e}"))?;

    // `moov` ends the file; growing it moves no sample, leaving every chunk offset valid.
    out.write_all(&head)?;
    for (start, end) in runs {
        source.seek(SeekFrom::Start(start))?;
        let copied = std::io::copy(&mut (&mut *source).take(end - start), out)?;
        anyhow::ensure!(copied == end - start, "DASH track ended inside a sample");
    }
    out.write_all(&moov)?;
    Ok(())
}

/// The encoder delay the source declares: the first edit's `media_time`, in media timescale, when
/// it skips samples. The muxer writes no edit list; without it a player would play the AAC
/// priming samples as sound.
fn source_priming<R: Read + Seek>(source: &mut R, len: u64) -> anyhow::Result<Option<i64>> {
    let moov = top_level_box(source, len, b"moov")?
        .ok_or_else(|| anyhow::anyhow!("DASH track has no moov box"))?;
    let (moov, _) = MoovBox::decode(&moov)
        .map_err(|e| anyhow::anyhow!("DASH track's moov box is unreadable: {e}"))?;
    let media_time = moov
        .trak_boxes
        .first()
        .and_then(|trak| trak.edts_box.as_ref())
        .and_then(|edts| edts.elst_box.as_ref())
        .and_then(|elst| elst.entries.first())
        .map(|entry| entry.media_time);
    Ok(media_time.filter(|t| *t > 0))
}

/// One edit starting `media_time` into the media and lasting the rest of it, with the movie and
/// track durations shortened to match. Left out when that span is empty or does not fit 32 bits.
fn restore_priming(moov: &mut MoovBox, media_time: i64) {
    let movie_timescale = u128::from(moov.mvhd_box.timescale.get());
    let Some(trak) = moov.trak_boxes.first_mut() else {
        return;
    };
    let mdhd = &trak.mdia_box.mdhd_box;
    let media_timescale = u128::from(mdhd.timescale.get());
    let Some(span) = u128::from(mdhd.duration).checked_sub(media_time as u128) else {
        return;
    };
    let presentation = (span * movie_timescale + media_timescale / 2) / media_timescale;
    let Ok(presentation) = u32::try_from(presentation) else {
        return;
    };
    if presentation == 0 {
        return;
    }
    let presentation = u64::from(presentation);
    trak.edts_box = Some(EdtsBox {
        elst_box: Some(ElstBox {
            entries: vec![ElstEntry {
                edit_duration: presentation,
                media_time,
                media_rate: FixedPointNumber::new(1, 0),
            }],
        }),
        unknown_boxes: vec![],
    });
    trak.tkhd_box.duration = presentation;
    moov.mvhd_box.duration = presentation;
}

/// The first top-level box of `kind` in the `len`-byte `source`, header included, or `None` when
/// the chain breaks first. Only the headers are read on the way.
fn top_level_box<R: Read + Seek>(
    source: &mut R,
    len: u64,
    kind: &[u8; 4],
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut at = 0u64;
    while at.checked_add(8).is_some_and(|end| end <= len) {
        let header = read_range(source, len, at, Some(16))?;
        let size = match u32::from_be_bytes(header[..4].try_into()?) {
            0 => len - at,
            1 => match header.get(8..16) {
                Some(ext) => u64::from_be_bytes(ext.try_into()?),
                None => return Ok(None),
            },
            size => u64::from(size),
        };
        let Some(end) = at.checked_add(size).filter(|end| *end <= len && size >= 8) else {
            return Ok(None);
        };
        if &header[4..8] == kind {
            return read_range(source, len, at, Some(usize::try_from(size)?)).map(Some);
        }
        at = end;
    }
    Ok(None)
}

#[cfg(test)]
#[path = "../../tests/unit/audio/fmp4_remux.rs"]
mod tests;
