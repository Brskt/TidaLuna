//! The seek a bypass decode loop owes an attempt, and what a failed attempt becomes.

/// A seek target and the generation that names it to the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SeekRequest {
    pub(crate) secs: f64,
    pub(crate) gen_id: u32,
}

/// The seek the decode loop still owes an attempt.
#[derive(Debug)]
pub(crate) enum PendingSeek {
    Idle,
    /// The initial seek, the only one a miss may keep armed.
    Initial(SeekRequest),
    /// A live seek that arrived while throttled or parked: applied on the next pass.
    Live(SeekRequest),
}

impl PendingSeek {
    /// A pending live seek skips the wait (it must reach the flushing handler); the initial one
    /// does not.
    pub(crate) fn throttles(&self) -> bool {
        !matches!(self, Self::Live(_))
    }

    pub(crate) fn live(&mut self, request: SeekRequest) {
        *self = Self::Live(request);
    }

    pub(crate) fn take(&mut self) -> Option<Attempt> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Initial(request) => Some(Attempt {
                request,
                initial: true,
            }),
            Self::Live(request) => Some(Attempt::live(request)),
        }
    }
}

/// One seek about to be applied.
#[derive(Debug)]
pub(crate) struct Attempt {
    pub(crate) request: SeekRequest,
    initial: bool,
}

/// What a failed attempt becomes.
#[derive(Debug)]
pub(crate) enum Miss {
    Retry(SeekRequest),
    Refuse(SeekRequest),
}

impl Attempt {
    pub(crate) fn live(request: SeekRequest) -> Self {
        Self {
            request,
            initial: false,
        }
    }

    /// Asked for while the track plays, unlike the seek a stream opens with.
    pub(crate) fn is_live(&self) -> bool {
        !self.initial
    }

    /// An initial seek the download failed stays armed. Any other miss is a verdict on the target,
    /// refused to its caller: bytes not downloaded yet block a read, they do not fail it.
    pub(crate) fn miss(self, download_failed: bool) -> Miss {
        if self.initial && download_failed {
            Miss::Retry(self.request)
        } else {
            Miss::Refuse(self.request)
        }
    }
}
