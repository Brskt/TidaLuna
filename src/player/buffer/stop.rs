//! Why a download or a read ends.

use std::io;

/// Why a download gave up. Kept alongside the message because the two answers the
/// reader owes are opposite: a dead connection raises the no-connection banner and
/// holds the queue where it is, an unusable source reports a media error and lets the
/// queue advance. Reported as one kind, they were indistinguishable, and every source
/// failure borrowed the network's answer.
#[derive(Clone, Copy)]
pub enum DownloadFailure {
    /// The connection is gone: a send that never left, or a reconnect budget spent unanswered.
    Network,
    /// The connection worked and its answer is unusable: a rejected status, a key that does not
    /// decrypt, or a status the reconnects still met when their budget ran out.
    Source,
}

/// Why a read stopped because someone asked. Carried INSIDE the error rather than encoded as its
/// kind, because `ErrorKind` is shared with std and symphonia, which mints `Other` for two
/// meanings of its own: a stop deduced from a kind is a guess, read off the payload it is a fact.
///
/// The kind stays `Other` all the same: `Interrupted` is the one kind symphonia's
/// `read_buf_exact` retries without limit, and both stops here are latched, so every retry
/// returns at once and spins the decode thread at full CPU.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadStop {
    /// The whole buffer was cancelled: no reader of it is served again.
    StreamCancelled,
    /// This reader alone was retired (a stale exclusive stream after a mode switch) while
    /// the buffer goes on serving whoever else holds it.
    ReaderRetired,
    /// A seek is waiting on this decoder, which is parked for bytes: it reads on after it.
    SeekPending,
    /// The read asked for bytes nobody holds, and was told not to wait for them.
    Unheld,
}

impl ReadStop {
    /// Reads the stop back off an error a decoder caught, and owns that discrimination: no
    /// consumer has to re-derive it from a kind.
    pub fn from_io(err: &io::Error) -> Option<Self> {
        err.get_ref()?.downcast_ref::<Self>().copied()
    }

    /// Which deliberate stop ended a read, if that is what ended it. Asked of the error's payload
    /// rather than of its kind, because `ErrorKind::Other` is a shared vocabulary: the buffer keeps
    /// every real failure out of it by naming discipline alone, and symphonia mints its own `Other`
    /// inside the Vorbis bit reader. The payload is put there by the site that knew why.
    pub fn of(e: &symphonia::core::errors::Error) -> Option<Self> {
        match e {
            symphonia::core::errors::Error::IoError(io) => Self::from_io(io),
            _ => None,
        }
    }
}

impl std::fmt::Display for ReadStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StreamCancelled => "streaming cancelled",
            Self::ReaderRetired => "reader retired",
            Self::SeekPending => "a seek is waiting",
            Self::Unheld => "bytes not held",
        })
    }
}

impl std::error::Error for ReadStop {}

impl DownloadFailure {
    /// The two kinds a reader can tell apart. `Other` stays reserved for the deliberate
    /// stops above, which announce nothing.
    pub(super) fn kind(self) -> io::ErrorKind {
        match self {
            Self::Network => io::ErrorKind::ConnectionAborted,
            Self::Source => io::ErrorKind::InvalidData,
        }
    }
}

impl std::fmt::Display for DownloadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Network => "connection gone",
            Self::Source => "source unusable",
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/buffer/stop.rs"]
mod tests;
