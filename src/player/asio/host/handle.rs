use core::sync::atomic::AtomicU32;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use super::control::control_thread;
use super::{AsioCommand, AsioEvent};
use crate::player::normalization::Normalization;

/// Player-facing handle to the ASIO control thread. Mirrors `ExclusiveHandle`.
pub(crate) struct AsioHandle {
    cmd_tx: mpsc::Sender<AsioCommand>,
    event_rx: mpsc::Receiver<AsioEvent>,
    thread: Option<JoinHandle<()>>,
}

impl AsioHandle {
    /// Spawn the ASIO control thread. On the first `StartStream` it opens
    /// `requested_driver` when that names an installed driver, else the first
    /// enumerated one that opens. `gain` is the shared digital-gain cell (f32 bits).
    /// `None` when the OS refuses the thread. `thread::spawn` would panic there, on the
    /// player thread that called it, and nothing respawns that one.
    pub(crate) fn spawn(
        gain: Arc<AtomicU32>,
        normalization: Normalization,
        requested_driver: Option<String>,
    ) -> Option<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AsioCommand>();
        let (event_tx, event_rx) = mpsc::channel::<AsioEvent>();
        let thread = match thread::Builder::new()
            .name("asio-control".into())
            .spawn(move || control_thread(gain, normalization, requested_driver, cmd_rx, event_tx))
        {
            Ok(t) => t,
            Err(e) => {
                crate::verr!("[ASIO] cannot spawn the control thread: {e}");
                return None;
            }
        };
        Some(Self {
            cmd_tx,
            event_rx,
            thread: Some(thread),
        })
    }

    /// A handle wired to channels the caller owns, with no control thread behind it: a test
    /// can hand the player the very events a driver would have sent. `thread: None` is what
    /// keeps `Drop` from joining one that was never spawned.
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, mpsc::Sender<AsioEvent>, mpsc::Receiver<AsioCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AsioCommand>();
        let (event_tx, event_rx) = mpsc::channel::<AsioEvent>();
        (
            Self {
                cmd_tx,
                event_rx,
                thread: None,
            },
            event_tx,
            cmd_rx,
        )
    }

    pub(crate) fn send(&self, cmd: AsioCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// True once the control thread has stopped, whatever ended it. A FACT, not a timer:
    /// polling it cannot misfire the way a deadline can. Reads the handle without
    /// taking it, leaving `shutdown` and `Drop` free to park or join as before.
    /// Does NOT cover the ASIO real-time callback: it is `extern "system"`, and a panic
    /// there aborts the process before any supervisor could run.
    pub(crate) fn is_dead(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| t.is_finished())
    }

    pub(crate) fn command_sender(&self) -> mpsc::Sender<AsioCommand> {
        self.cmd_tx.clone()
    }

    pub(crate) fn poll_events(&self) -> Vec<AsioEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    /// Send Shutdown and hand back the control thread's JoinHandle WITHOUT
    /// joining: ASIOStop/dispose/Release take as long as the driver wants,
    /// and joining here froze the player command thread. The caller parks the
    /// handle and must see it finish before any ASIO respawn (ASIO loads one
    /// driver at a time).
    #[must_use]
    pub(crate) fn shutdown(mut self) -> Option<JoinHandle<()>> {
        let sent = self.cmd_tx.send(AsioCommand::Shutdown).is_ok();
        let parked = self.thread.take();
        // A dead control thread refuses the send and an already-reaped handle parks
        // nothing: a timing marker has to report what happened, not what was attempted.
        crate::vprintln!(
            "[ASIO] teardown: Shutdown {}, thread {}",
            if sent {
                "sent"
            } else {
                "refused (control thread gone)"
            },
            if parked.is_some() {
                "parked"
            } else {
                "already reaped"
            }
        );
        parked
    }
}

impl Drop for AsioHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AsioCommand::Shutdown);
        if let Some(h) = self.thread.take() {
            // Whoever drops a live handle pays the join here, park or no park.
            let began = std::time::Instant::now();
            let _ = h.join();
            crate::vprintln!(
                "[ASIO] teardown: joined in Drop, caller blocked {:.2}ms",
                began.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
