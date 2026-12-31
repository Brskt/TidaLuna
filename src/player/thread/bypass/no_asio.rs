//! Stubs of the ASIO methods for hosts with no ASIO, a Windows driver model.

use super::transport::Transport;
use crate::player::PlayerEvent;
use crate::player::buffer::RamBuffer;
use crate::player::thread::PlayerThread;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(super) fn tell_asio(&self, _: Transport, _: u32) {}

    pub(super) fn spawn_asio_decoder(&mut self, _: RamBuffer, _: Option<f64>, _: bool) -> bool {
        false
    }

    pub(super) fn ensure_asio_handle(&mut self) -> bool {
        self.is_asio_mode = false;
        false
    }

    pub(in crate::player::thread) fn reap_asio_teardown_within(
        &mut self,
        _: std::time::Duration,
    ) -> bool {
        true
    }
}
