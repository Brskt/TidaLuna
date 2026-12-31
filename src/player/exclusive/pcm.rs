use crate::player::asio::convert::apply_gain;

/// How a device stores one sample, little-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player) enum PcmLayout {
    Int16,
    /// Three packed bytes.
    Int24,
    /// Holds a shallower source in its upper bits.
    Int32,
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

/// Convert source PCM bytes to the layout the device takes.
/// Source is always integer PCM at `src_bps` bits.
pub(super) fn convert_pcm_frame(
    src: &[u8],
    src_bps: u32,
    dst: PcmLayout,
    gain: f32,
    out: &mut Vec<u8>,
) {
    let src_bytes_per_sample = (src_bps / 8) as usize;
    out.clear();
    out.reserve(src.len() / src_bytes_per_sample * dst.bytes_per_sample());

    for sample_bytes in src.chunks_exact(src_bytes_per_sample) {
        // Read source sample as i32 (sign-extended)
        let sample_i32: i32 = match src_bps {
            16 => {
                let val = i16::from_le_bytes([sample_bytes[0], sample_bytes[1]]);
                val as i32
            }
            24 => {
                let val = (sample_bytes[0] as i32)
                    | ((sample_bytes[1] as i32) << 8)
                    | ((sample_bytes[2] as i32) << 16);
                // Sign extend from 24 bits
                if val & 0x800000 != 0 {
                    val | !0xFFFFFF
                } else {
                    val
                }
            }
            32 => i32::from_le_bytes([
                sample_bytes[0],
                sample_bytes[1],
                sample_bytes[2],
                sample_bytes[3],
            ]),
            _ => 0,
        };

        // Digital gain (<1.0 attenuates; 1.0 leaves the sample untouched).
        let sample_i32 = apply_gain(sample_i32, gain);

        write_sample(sample_i32, src_bps, dst, out);
    }
}

fn write_sample(sample_i32: i32, src_bps: u32, dst: PcmLayout, out: &mut Vec<u8>) {
    match dst {
        PcmLayout::Float32 => {
            // Convert to f32 normalized [-1.0, 1.0]
            let max_val = (1i64 << (src_bps - 1)) as f32;
            let f = (sample_i32 as f32) / max_val;
            out.extend_from_slice(&f.to_le_bytes());
        }
        PcmLayout::Int16 => {
            let val = match src_bps {
                16 => sample_i32 as i16,
                24 => (sample_i32 >> 8) as i16,
                32 => (sample_i32 >> 16) as i16,
                _ => 0,
            };
            out.extend_from_slice(&val.to_le_bytes());
        }
        PcmLayout::Int24 => {
            let val = match src_bps {
                16 => sample_i32 << 8,
                24 => sample_i32,
                32 => sample_i32 >> 8,
                _ => 0,
            };
            out.push((val & 0xFF) as u8);
            out.push(((val >> 8) & 0xFF) as u8);
            out.push(((val >> 16) & 0xFF) as u8);
        }
        PcmLayout::Int32 => {
            let val = match src_bps {
                16 => sample_i32 << 16,
                24 => sample_i32 << 8,
                32 => sample_i32,
                _ => 0,
            };
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
}
