//! The rate and channel count a track's header declares, read once for the probe that opens the
//! output and for the decode thread that builds the pipeline: both describe the same format.

use std::fmt;
use symphonia::core::codecs::audio::AudioCodecParameters;

/// What a header that names nothing is taken to mean: the defaults the engine always used.
const ASSUMED_SAMPLE_RATE: u32 = 44_100;
const ASSUMED_CHANNELS: u16 = 2;

/// A declared value no output can be opened for and no pipeline can divide by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceFormatError {
    SampleRate(u32),
    ChannelCount(usize),
}

impl fmt::Display for SourceFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SampleRate(rate) => write!(f, "the header declares a sample rate of {rate} Hz"),
            Self::ChannelCount(count) => write!(f, "the header declares {count} channels"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceFormat {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
}

impl SourceFormat {
    /// An absent value keeps the default; a present one that is zero (symphonia narrows an MKV
    /// count of 65536 to 0) or wider than `u16` (an ambisonic or custom layout) is refused.
    pub(crate) fn of(params: &AudioCodecParameters) -> Result<Self, SourceFormatError> {
        let sample_rate = match params.sample_rate {
            None => ASSUMED_SAMPLE_RATE,
            Some(0) => return Err(SourceFormatError::SampleRate(0)),
            Some(rate) => rate,
        };
        let channels = match params.channels.as_ref().map(|c| c.count()) {
            None => ASSUMED_CHANNELS,
            Some(count) => u16::try_from(count)
                .ok()
                .filter(|&n| n != 0)
                .ok_or(SourceFormatError::ChannelCount(count))?,
        };
        Ok(Self {
            sample_rate,
            channels,
        })
    }
}
