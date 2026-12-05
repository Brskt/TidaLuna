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
    /// The initial seek failed on data not downloaded yet: retried every pass, never refused.
    Retry(SeekRequest),
    /// A live seek that arrived while throttled or parked: applied on the next pass.
    Live(SeekRequest),
}

impl PendingSeek {
    /// A pending live seek skips the wait (it must reach the flushing handler); a retry does not.
    pub(crate) fn throttles(&self) -> bool {
        !matches!(self, Self::Live(_))
    }

    pub(crate) fn live(&mut self, request: SeekRequest) {
        *self = Self::Live(request);
    }

    pub(crate) fn take(&mut self) -> Option<Attempt> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Retry(request) => Some(Attempt {
                request,
                retry: true,
            }),
            Self::Live(request) => Some(Attempt::live(request)),
        }
    }
}

/// One seek about to be applied, and whether it came from the retry slot.
#[derive(Debug)]
pub(crate) struct Attempt {
    pub(crate) request: SeekRequest,
    retry: bool,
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
            retry: false,
        }
    }

    /// A failed retry stays armed; a failed live seek is refused to its own caller.
    pub(crate) fn miss(self) -> Miss {
        if self.retry {
            Miss::Retry(self.request)
        } else {
            Miss::Refuse(self.request)
        }
    }
}
