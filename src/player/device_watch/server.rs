use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use pulseaudio::protocol::{Command, SubscriptionEventType};

use super::{Change, Signal};
use crate::player::pulse::{LISTS, Server};

/// Between two tries to reach a server that is not there: it announces its return nowhere.
const RETRY: Duration = Duration::from_secs(5);

/// Follows the sound server's outputs, which come and go while the cards stay: a Bluetooth
/// headset, another profile of the same card. Watching stops when this drops.
pub(super) struct Watch {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Stop {
    state: Mutex<State>,
    stopped: Condvar,
}

#[derive(Default)]
struct State {
    stopped: bool,
    /// The followed connection: shutting it down wakes the thread that reads it.
    followed: Option<UnixStream>,
}

impl Stop {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the watch was dropped, now or within `wait`.
    fn within(&self, wait: Duration) -> bool {
        self.stopped
            .wait_timeout_while(self.state(), wait, |state| !state.stopped)
            .unwrap_or_else(|e| e.into_inner())
            .0
            .stopped
    }
}

pub(super) fn start(signal: Signal) -> Result<Watch, String> {
    let stop = Arc::new(Stop::default());
    let watched = stop.clone();
    let thread = std::thread::Builder::new()
        .name("pulse-watch".into())
        .spawn(move || run(&watched, &signal))
        .map_err(|e| format!("thread: {e}"))?;
    Ok(Watch {
        stop,
        thread: Some(thread),
    })
}

fn run(stop: &Stop, signal: &Signal) {
    let mut was_away = false;
    loop {
        if let Some(server) = subscribed(stop) {
            // Whatever came or went while it was away raised no event.
            if was_away {
                signal(Change::Devices);
            }
            follow(server, signal);
        }
        was_away = true;
        if stop.within(RETRY) {
            return;
        }
    }
}

fn subscribed(stop: &Stop) -> Option<Server> {
    let mut server = Server::connect(LISTS)?;
    server
        .follow_sinks()
        .inspect_err(|e| crate::vprintln!("[PULSE]  the outputs cannot be followed: {e}"))
        .ok()?;
    let mut state = stop.state();
    if state.stopped {
        return None;
    }
    state.followed = server.socket().try_clone().ok();
    // Without that handle nothing could wake the read, and the drop would wait for ever.
    state.followed.is_some().then_some(server)
}

/// Returns when the connection ends: the server went, or the watch was dropped.
fn follow(mut server: Server, signal: &Signal) {
    while let Ok(message) = server.next() {
        // An output also reports each change of its own volume.
        if let Some(Command::SubscribeEvent(event)) = message
            && event.event_type != SubscriptionEventType::Changed
        {
            signal(Change::Devices);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut state = self.stop.state();
        state.stopped = true;
        if let Some(followed) = state.followed.take() {
            let _ = followed.shutdown(Shutdown::Both);
        }
        drop(state);
        self.stop.stopped.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
