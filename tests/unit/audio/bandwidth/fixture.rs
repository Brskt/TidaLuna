//! What the tests of `src/audio/bandwidth/` share, attached once to its `mod.rs` by `#[path]`.

use super::{TokenRequest, TrafficClass};
use std::collections::VecDeque;
use tokio::sync::oneshot;

/// A preload queued behind a shut gate, sized so the caller can be told apart from the
/// budget. `bytes` and `remaining` start equal, the way `acquire` builds one.
pub(super) fn queued_preload(bytes: u32) -> (VecDeque<TokenRequest>, oneshot::Receiver<()>) {
    let (reply, rx) = oneshot::channel();
    let mut queue = VecDeque::new();
    queue.push_back(TokenRequest {
        class: TrafficClass::Preload,
        bytes,
        remaining: bytes,
        reply,
    });
    (queue, rx)
}
