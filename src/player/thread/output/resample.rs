use rubato::Resampler;

/// Source frames the resampler takes per call. Shared with the tests, which size their
/// fixtures against it: a private literal would let the two drift apart in silence.
const CHUNK_SIZE: usize = 1024;

pub(in crate::player::thread) struct AudioPipeline {
    /// Absent when source and output share a rate: a sinc filter at ratio 1.0 returns
    /// samples that were already correct, minus a low-pass and a lead-in delay. Rate parity
    /// gets the channel remap alone.
    resampler: Option<rubato::Async<f32>>,
    source_channels: usize,
    output_channels: usize,
    accum: Vec<Vec<f32>>,
    accum_frames: usize,
    /// One chunk's resampled output, reused: a packet allocates nothing here.
    scratch: Vec<f32>,
}

impl AudioPipeline {
    /// Fails rather than panics: the rate pair comes from a container header and a device,
    /// neither of which this thread controls, and a panic here takes the decode thread down
    /// without a `Finished` or an `Error` for the player to act on.
    pub fn new(
        source_rate: u32,
        output_rate: u32,
        source_channels: usize,
        output_channels: usize,
    ) -> Result<Self, String> {
        let resampler = if source_rate == output_rate {
            None
        } else {
            let params = rubato::SincInterpolationParameters {
                sinc_len: 256,
                f_cutoff: Some(0.95),
                interpolation: rubato::SincInterpolationType::Linear,
                oversampling_factor: 256,
                window: rubato::WindowFunction::BlackmanHarris2,
            };
            Some(
                rubato::Async::<f32>::new_sinc(
                    output_rate as f64 / source_rate as f64,
                    2.0,
                    &params,
                    CHUNK_SIZE,
                    source_channels,
                    rubato::FixedAsync::Input,
                )
                .map_err(|e| format!("resampler {source_rate} -> {output_rate}: {e}"))?,
            )
        };

        // The accumulator stages frames for the resampler and has no second reader: rate parity
        // leaves it unbuilt rather than holding a buffer `process_into` and `flush` both skip.
        let accum = if resampler.is_some() {
            vec![Vec::with_capacity(CHUNK_SIZE * 2); source_channels]
        } else {
            Vec::new()
        };
        let scratch = match &resampler {
            Some(r) => vec![0.0; r.output_frames_max() * source_channels],
            None => Vec::new(),
        };

        Ok(Self {
            resampler,
            source_channels,
            output_channels,
            accum,
            accum_frames: 0,
            scratch,
        })
    }

    pub fn resamples(&self) -> bool {
        self.resampler.is_some()
    }

    /// Replaces `output` with the packet's samples: cleared first, or the previous packet would
    /// play again. Errors instead of dropping the chunk: a gated log paired with an
    /// unconditional drain lets a whole track vanish under normal-looking playback.
    pub fn process_into(
        &mut self,
        interleaved: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<(), String> {
        use audioadapter_buffers::direct::{InterleavedSlice, SequentialSliceOfVecs};

        let Self {
            resampler,
            source_channels,
            output_channels,
            accum,
            accum_frames,
            scratch,
        } = self;
        let (src_ch, out_ch) = (*source_channels, *output_channels);
        output.clear();

        let Some(resampler) = resampler.as_mut() else {
            remap_channels(interleaved, src_ch, out_ch, output);
            return Ok(());
        };

        let frames = interleaved.chunks_exact(src_ch);
        *accum_frames += frames.len();
        for frame in frames {
            for (channel, &sample) in accum.iter_mut().zip(frame) {
                channel.push(sample);
            }
        }

        let scratch_frames = scratch.len() / src_ch;
        while *accum_frames >= CHUNK_SIZE {
            let written = {
                let input = SequentialSliceOfVecs::new(accum, src_ch, CHUNK_SIZE)
                    .map_err(|e| format!("resampler input rejected: {e}"))?;
                let mut out =
                    InterleavedSlice::new_mut(scratch.as_mut_slice(), src_ch, scratch_frames)
                        .map_err(|e| format!("resampler output rejected: {e}"))?;
                let (_consumed, written) = resampler
                    .process_into_buffer(&input, &mut out, None)
                    .map_err(|e| format!("resampling failed: {e}"))?;
                written
            };
            remap_channels(&scratch[..written * src_ch], src_ch, out_ch, output);

            for ch in accum.iter_mut() {
                ch.drain(..CHUNK_SIZE);
            }
            *accum_frames -= CHUNK_SIZE;
        }

        Ok(())
    }

    pub fn flush(&mut self) -> Result<Vec<f32>, String> {
        use audioadapter_buffers::direct::SequentialSliceOfVecs;
        use rubato::Indexing;

        let Self {
            resampler,
            source_channels,
            output_channels,
            accum,
            accum_frames,
            ..
        } = self;
        let (src_ch, out_ch) = (*source_channels, *output_channels);

        // Nothing accumulates without a resampler: `process_into` remaps and returns in one go.
        let Some(resampler) = resampler.as_mut() else {
            return Ok(Vec::new());
        };
        if *accum_frames == 0 {
            return Ok(Vec::new());
        }

        let partial_frames = *accum_frames;
        for ch in accum.iter_mut() {
            ch.resize(CHUNK_SIZE, 0.0);
        }

        let out_max = resampler.output_frames_max();
        let mut out_buf =
            audioadapter_buffers::owned::InterleavedOwned::<f32>::new(0.0, src_ch, out_max);

        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(partial_frames),
            active_channels_mask: None,
        };

        let written = {
            let adapter = SequentialSliceOfVecs::new(accum, src_ch, CHUNK_SIZE)
                .map_err(|e| format!("resampler input rejected: {e}"))?;
            let (_consumed, written) = resampler
                .process_into_buffer(&adapter, &mut out_buf, Some(&indexing))
                .map_err(|e| format!("flushing the resampler failed: {e}"))?;
            written
        };

        let mut output = Vec::new();
        let data = out_buf.take_data();
        remap_channels(&data[..written * src_ch], src_ch, out_ch, &mut output);

        for ch in accum.iter_mut() {
            ch.clear();
        }
        *accum_frames = 0;
        Ok(output)
    }

    pub fn reset(&mut self) {
        for ch in &mut self.accum {
            ch.clear();
        }
        self.accum_frames = 0;
        if let Some(resampler) = self.resampler.as_mut() {
            // The sinc history holds up to `sinc_len` frames of pre-seek audio; leaving it
            // loaded bleeds them into the first output after the seek.
            resampler.reset();
        }
    }
}

/// Free function rather than a method: `process_into` holds a split borrow of the accumulator
/// and the resampler, which a `&self` receiver would conflict with.
fn remap_channels(data: &[f32], src_ch: usize, out_ch: usize, output: &mut Vec<f32>) {
    let frames = data.len() / src_ch;
    output.reserve(frames * out_ch);

    if src_ch == out_ch {
        output.extend_from_slice(data);
        return;
    }

    // A headset in call mode has one channel: both sides of the track go to it.
    if (src_ch, out_ch) == (2, 1) {
        let (frames, _) = data.as_chunks::<2>();
        output.extend(frames.iter().map(|[left, right]| (left + right) / 2.0));
        return;
    }

    for frame in data.chunks_exact(src_ch) {
        // Past the source's channels: a mono source repeats, a wider one is silent.
        let pad = if src_ch == 1 { frame[0] } else { 0.0 };
        output.extend(
            frame
                .iter()
                .copied()
                .chain(std::iter::repeat(pad))
                .take(out_ch),
        );
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/output/resample.rs"]
mod tests;
