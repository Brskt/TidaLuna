//! When an announcement reaches the OS. The rule lives here, free of any OS call, driven by a
//! clock of the caller's choosing.

use std::time::{Duration, Instant};

use souvlaki::MediaPlayback;

use super::Announced;

/// The two kinds of announcement, each with its own memo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Metadata,
    Playback,
}

/// An announcement due to the OS.
#[derive(Debug, PartialEq)]
pub(super) enum Out {
    Metadata(Announced),
    Playback(MediaPlayback),
}

impl Out {
    fn kind(&self) -> Kind {
        match self {
            Self::Metadata(_) => Kind::Metadata,
            Self::Playback(_) => Kind::Playback,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Next {
    Send(Out),
    /// Something is held, due once this much time has passed.
    WaitFor(Duration),
    Idle,
}

/// One kind's memo: what the OS holds, and what it is still owed.
struct Lane<T> {
    /// Written only after a successful call: a failed one leaves the OS holding something else,
    /// which the next offer must correct.
    sent: Option<T>,
    /// The latest offer not yet sent; a newer one replaces it.
    held: Option<T>,
}

impl<T: PartialEq> Lane<T> {
    const EMPTY: Self = Self {
        sent: None,
        held: None,
    };

    /// Returns false when the offer changes nothing the OS ends on. Compared with the latest offer,
    /// not the last send: offering the sent value again while another is held drops the held one,
    /// or the OS would end on a value the caller already left.
    fn offer(&mut self, value: T) -> bool {
        if self.held.as_ref().or(self.sent.as_ref()) == Some(&value) {
            return false;
        }
        if self.sent.as_ref() == Some(&value) {
            self.held = None;
            return false;
        }
        self.held = Some(value);
        true
    }
}

pub(super) struct Pacing {
    /// The least time between two calls.
    gap: Duration,
    last: Option<(Instant, Kind)>,
    metadata: Lane<Announced>,
    playback: Lane<MediaPlayback>,
}

impl Pacing {
    pub(super) fn new(gap: Duration) -> Self {
        Self {
            gap,
            last: None,
            metadata: Lane::EMPTY,
            playback: Lane::EMPTY,
        }
    }

    /// Starts the gap from the calls made before any offer: a placeholder title, then `playback`,
    /// which counts as sent only when it landed.
    pub(super) fn primed(&mut self, now: Instant, playback: Option<MediaPlayback>) {
        self.last = Some((now, Kind::Playback));
        self.playback.sent = playback;
    }

    /// The playback state the OS holds.
    pub(super) fn shown(&self) -> Option<&MediaPlayback> {
        self.playback.sent.as_ref()
    }

    pub(super) fn offer_metadata(&mut self, announced: Announced) -> bool {
        self.metadata.offer(announced)
    }

    pub(super) fn offer_playback(&mut self, playback: MediaPlayback) -> bool {
        self.playback.offer(playback)
    }

    /// What to do now. With both kinds held, the kind not sent last goes first: a play following a
    /// title must not wait behind a re-announcement of that title with its measured length.
    pub(super) fn next(&mut self, now: Instant) -> Next {
        let (metadata, playback) = (self.metadata.held.is_some(), self.playback.held.is_some());
        if !metadata && !playback {
            return Next::Idle;
        }
        if let Some((at, _)) = self.last {
            let ready = at + self.gap;
            if now < ready {
                return Next::WaitFor(ready - now);
            }
        }
        let metadata_first = match self.last {
            Some((_, Kind::Metadata)) => !playback,
            _ => metadata,
        };
        if metadata_first {
            self.metadata.held.take().map(Out::Metadata)
        } else {
            self.playback.held.take().map(Out::Playback)
        }
        .map_or(Next::Idle, Next::Send)
    }

    /// Records a call `next` asked for. It counts against the gap whether or not the OS took it.
    pub(super) fn sent(&mut self, out: Out, landed: bool, now: Instant) {
        self.last = Some((now, out.kind()));
        if !landed {
            return;
        }
        match out {
            Out::Metadata(announced) => self.metadata.sent = Some(announced),
            Out::Playback(playback) => self.playback.sent = Some(playback),
        }
    }
}
