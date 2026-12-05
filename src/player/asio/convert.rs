//! Pure PCM conversion for the ASIO output backend.
//!
//! `write_dst_sample` mirrors `wasapi::endpoint::convert_pcm_frame`'s byte math for a 32-bit
//! source; ASIO output is bit-identical to the exclusive WASAPI path; the RT host deinterleaves
//! inline into the per-channel buffers. Platform-independent, and unit-tested on any host.
#![cfg_attr(not(target_os = "windows"), expect(dead_code))]

/// The ASIO output sample types we support (a subset of `ASIOSampleType`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AsioSampleType {
    Int16,
    Int24,
    Int32,
    Float32,
}

impl AsioSampleType {
    /// Bytes one sample occupies in an ASIO buffer. Int24 is 3 packed bytes, not
    /// 24 bits in a 32-bit word.
    pub(crate) fn bytes_per_sample(self) -> usize {
        match self {
            AsioSampleType::Int16 => 2,
            AsioSampleType::Int24 => 3,
            AsioSampleType::Int32 | AsioSampleType::Float32 => 4,
        }
    }

    /// Map a driver's `ASIOSampleType` code to a type we render, or `None` for
    /// unsupported formats (MSB, Float64, DSD).
    pub(crate) fn from_asio(code: i32) -> Option<AsioSampleType> {
        match code {
            16 => Some(AsioSampleType::Int16),   // ASIOSTInt16LSB
            17 => Some(AsioSampleType::Int24),   // ASIOSTInt24LSB
            18 => Some(AsioSampleType::Int32),   // ASIOSTInt32LSB
            19 => Some(AsioSampleType::Float32), // ASIOSTFloat32LSB
            _ => None,
        }
    }
}

/// Apply digital gain to a full-scale sample; unity is a bit-perfect passthrough.
pub(crate) fn apply_gain(sample: i32, gain: f32) -> i32 {
    if gain < 1.0 {
        ((sample as f32) * gain) as i32
    } else {
        sample
    }
}

/// Write one full-scale (MSB-justified) i32 sample into `out` as the ASIO sample type.
pub(crate) fn write_dst_sample(sample: i32, dst: AsioSampleType, out: &mut [u8]) {
    match dst {
        AsioSampleType::Int16 => out[..2].copy_from_slice(&((sample >> 16) as i16).to_le_bytes()),
        AsioSampleType::Int24 => out[..3].copy_from_slice(&(sample >> 8).to_le_bytes()[..3]),
        AsioSampleType::Int32 => out[..4].copy_from_slice(&sample.to_le_bytes()),
        AsioSampleType::Float32 => {
            out[..4].copy_from_slice(&(sample as f32 / 2_147_483_648.0).to_le_bytes());
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/asio/convert.rs"]
mod tests;
