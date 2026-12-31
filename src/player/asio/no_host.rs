//! No ASIO driver outside Windows: a handle that nothing can make.

use crate::player::normalization::Normalization;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::thread::JoinHandle;

pub(crate) enum AsioHandle {}

impl AsioHandle {
    pub(crate) fn spawn(_: Arc<AtomicU32>, _: Normalization, _: Option<String>) -> Option<Self> {
        None
    }

    pub(crate) fn shutdown(self) -> Option<JoinHandle<()>> {
        match self {}
    }
}
