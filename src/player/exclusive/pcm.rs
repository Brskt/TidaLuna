use crate::player::asio::convert::apply_gain;

/// How a device stores one sample, little-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player) enum PcmLayout {
    Int16,
    /// Three packed bytes.
    Int24,
    /// Holds a shallower source in its upper bits.
    Int32,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    Float32,
}

impl PcmLayout {
    pub(in crate::player) fn bytes_per_sample(self) -> usize {
        match self {
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 | Self::Float32 => 4,
        }
    }

    /// Whether source PCM of `src_bps` bits already is in this layout, byte for byte.
    pub(super) fn is_source(self, src_bps: u32) -> bool {
        matches!(
            (self, src_bps),
            (Self::Int16, 16) | (Self::Int24, 24) | (Self::Int32, 32)
        )
    }
}

/// Convert source PCM of `src_bps` bits to the layout the device takes. The gain applies on the
/// full 32 bits: a wider device keeps what the gain moves below the source's last bit.
pub(super) fn convert_pcm_frame(
    src: &[u8],
    src_bps: u32,
    dst: PcmLayout,
    gain: f32,
    out: &mut Vec<u8>,
) {
    match src_bps {
        16 => convert_from::<2>(src, dst, gain, out),
        24 => convert_from::<3>(src, dst, gain, out),
        _ => convert_from::<4>(src, dst, gain, out),
    }
}

fn convert_from<const SRC: usize>(src: &[u8], dst: PcmLayout, gain: f32, out: &mut Vec<u8>) {
    match dst {
        PcmLayout::Int16 => convert_each::<SRC, 2>(src, gain, out, upper_bytes),
        PcmLayout::Int24 => convert_each::<SRC, 3>(src, gain, out, upper_bytes),
        PcmLayout::Int32 => convert_each::<SRC, 4>(src, gain, out, upper_bytes),
        PcmLayout::Float32 => convert_each::<SRC, 4>(src, gain, out, |sample| {
            (sample as f32 / 2_147_483_648.0).to_le_bytes()
        }),
    }
}

/// Both widths are constants: a copy whose length is known only at run time costs more than the
/// rest of the work on a sample.
fn convert_each<const SRC: usize, const DST: usize>(
    src: &[u8],
    gain: f32,
    out: &mut Vec<u8>,
    store: impl Fn(i32) -> [u8; DST],
) {
    let (samples, _) = src.as_chunks::<SRC>();
    out.clear();
    out.resize(samples.len() * DST, 0);
    for (sample, stored) in samples.iter().zip(out.as_chunks_mut::<DST>().0) {
        let mut word = [0; 4];
        word[4 - SRC..].copy_from_slice(sample);
        *stored = store(apply_gain(i32::from_le_bytes(word), gain));
    }
}

fn upper_bytes<const DST: usize>(sample: i32) -> [u8; DST] {
    let mut stored = [0; DST];
    stored.copy_from_slice(&sample.to_le_bytes()[4 - DST..]);
    stored
}

#[cfg(test)]
#[path = "../../../tests/unit/player/exclusive/pcm.rs"]
mod tests;
