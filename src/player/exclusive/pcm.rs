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
    let src_bytes = (src_bps / 8) as usize;
    out.clear();
    out.reserve(src.len() / src_bytes * dst.bytes_per_sample());

    for sample in src.chunks_exact(src_bytes) {
        let mut word = [0; 4];
        word[4 - src_bytes..].copy_from_slice(sample);
        let sample = apply_gain(i32::from_le_bytes(word), gain);
        match dst {
            PcmLayout::Float32 => {
                out.extend_from_slice(&(sample as f32 / 2_147_483_648.0).to_le_bytes());
            }
            // The upper bytes of the word.
            _ => out.extend_from_slice(&sample.to_le_bytes()[4 - dst.bytes_per_sample()..]),
        }
    }
}
