//! Inbound text read off a socket and not yet handled, held to a byte budget. A reader takes its
//! message's share before parsing it. However much a peer sends, the trees waiting on a consumer
//! stay bounded: a parsed message holds up to 105 times its text.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Bytes of inbound text that may be parsed and waiting at once.
#[derive(Clone)]
pub(crate) struct InboundBudget(Arc<Semaphore>);

impl InboundBudget {
    /// A budget of `bytes` for messages of up to `frame_cap`. Refused when one such message could
    /// not fit: its reader would wait for good.
    pub(crate) fn new(bytes: usize, frame_cap: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            frame_cap <= bytes,
            "a message may outgrow the inbound budget"
        );
        Ok(Self(Arc::new(Semaphore::new(bytes))))
    }

    /// The share of a message of `len` bytes, once the budget has room for it. `None` when the
    /// budget is gone.
    pub(crate) async fn take(&self, len: usize) -> Option<Share> {
        let len = u32::try_from(len).ok()?;
        let permit = self.0.clone().acquire_many_owned(len).await.ok()?;
        Some(Share(Some(permit)))
    }
}

/// A message's share of an [`InboundBudget`], given back when it is dropped or released.
pub(crate) struct Share(Option<OwnedSemaphorePermit>);

impl Share {
    /// The share of a message built by hand, which no budget counted.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self(None)
    }

    /// Gives the share back while its message is kept.
    pub(crate) fn release(&mut self) {
        self.0 = None;
    }
}
