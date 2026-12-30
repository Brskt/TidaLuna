//! Whether the internet is gone: what a listener's download waits out, and what the page is told.

use crate::player::buffer::Waiter;
use crate::state::PROBE_CLIENT;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

/// How long a loss, and then a recovery, must last before it is told.
const SETTLE: Duration = Duration::from_secs(5);
/// Looks further apart than this mean the PC slept: that time counts for nothing.
const SLEPT: Duration = Duration::from_secs(30);
const PROBE_EVERY: Duration = Duration::from_secs(1);
const PROBE_BOUND: Duration = Duration::from_secs(4);
/// How long a listener's download waits for the internet to come back.
pub(crate) const PATIENCE: Duration = Duration::from_secs(300);
/// Reconnects given to a waiting reader while the internet, or the download's host, answers.
const TRIES: u32 = 8;
const BACKOFF: Duration = Duration::from_millis(250);

/// What a download does after a failed reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    After(Duration),
    GiveUp,
}

/// What a download's reconnects have spent. Only a waiting reader spends it.
#[derive(Default)]
pub(crate) struct Patience {
    pub(crate) made: u32,
    tries: u32,
    waited: Duration,
    seen_offline: Option<Instant>,
}

impl Patience {
    /// `offline`: the last send got no answer and neither did the last probe.
    pub(crate) fn next(&mut self, now: Instant, waiter: Waiter, offline: bool) -> Retry {
        let step = if waiter == Waiter::Listener && offline {
            if let Some(seen) = self.seen_offline.replace(now)
                && now - seen <= SLEPT
            {
                self.waited += now - seen;
            }
            if self.waited >= PATIENCE {
                return Retry::GiveUp;
            }
            self.tries = 0;
            self.made + 1
        } else {
            // The five minutes are for one unbroken wait.
            self.waited = Duration::ZERO;
            self.seen_offline = None;
            if waiter == Waiter::Nobody {
                self.made + 1
            } else {
                self.tries += 1;
                if self.tries > TRIES {
                    return Retry::GiveUp;
                }
                self.tries
            }
        };
        self.made += 1;
        Retry::After(BACKOFF * step.min(TRIES))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Unsure,
    Shown,
    Recovering,
}

/// What a probe's answer asks of the watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Wait,
    Lost,
    /// Told and over.
    Back,
    /// Over before anything was told.
    Forget,
}

/// The 5 s rules of the notice, from the suspicion to the end of the watch.
struct Rule {
    phase: Phase,
    since: Instant,
    seen: Instant,
}

impl Rule {
    fn new(now: Instant) -> Self {
        Self {
            phase: Phase::Unsure,
            since: now,
            seen: now,
        }
    }

    /// With `dry` (playback already out of audio), a loss is told at once.
    fn observe(&mut self, now: Instant, up: bool, dry: bool) -> Step {
        if now - std::mem::replace(&mut self.seen, now) > SLEPT {
            self.since = now;
        }
        match (self.phase, up) {
            (Phase::Unsure, true) => return Step::Forget,
            (Phase::Unsure, false) if dry || now - self.since >= SETTLE => {
                self.phase = Phase::Shown;
                return Step::Lost;
            }
            (Phase::Shown, true) => {
                self.phase = Phase::Recovering;
                self.since = now;
            }
            (Phase::Recovering, false) => self.phase = Phase::Shown,
            (Phase::Recovering, true) if now - self.since >= SETTLE => return Step::Back,
            (Phase::Unsure | Phase::Shown, false) | (Phase::Recovering, true) => {}
        }
        Step::Wait
    }
}

/// Some while the one watch runs, for every download and page: whether playback ran out of audio.
static WATCH: Mutex<Option<bool>> = Mutex::new(None);
/// Whether the last probe was answered. Until one is, it reads false and a download waits.
static INTERNET_UP: AtomicBool = AtomicBool::new(false);

pub(crate) fn internet_up() -> bool {
    INTERNET_UP.load(Relaxed)
}

fn watch() -> MutexGuard<'static, Option<bool>> {
    WATCH.lock().unwrap_or_else(|e| e.into_inner())
}

/// A send for `url` got no answer while playback needed it. The watch alone decides what that was.
pub(crate) fn suspect(url: &str, dry: bool) {
    match &mut *watch() {
        Some(ran_dry) => *ran_dry |= dry,
        closed => {
            *closed = Some(dry);
            tokio::spawn(run(targets(url)));
        }
    }
}

/// A load of the page's got no answer: the page waits to be told that the internet is back. No
/// sound ran dry on it, and the loss has to last like any other.
pub(crate) fn suspect_for_page() {
    crate::state::rt_handle().spawn(async { suspect("", false) });
}

/// Asked beside the failing host, which tells a lost connection from that host being down.
/// A test asks no TIDAL server.
const ALSO_ASKED: &[&str] = if cfg!(test) {
    &[]
} else {
    &["https://api.tidal.com"]
};

/// Origins alone: no path, query or credential of the failing url is sent.
fn targets(url: &str) -> Vec<String> {
    let origin = url::Url::parse(url)
        .ok()
        .map(|url| url.origin().ascii_serialization());
    origin
        .into_iter()
        .chain(ALSO_ASKED.iter().map(ToString::to_string))
        .collect()
}

/// Whether any host answers, with whatever status. A captive portal cannot pass for one over
/// https.
async fn reachable(targets: &[String]) -> bool {
    if targets.is_empty() {
        return false;
    }
    let asks = targets
        .iter()
        .map(|target| Box::pin(PROBE_CLIENT.head(target).send()));
    tokio::time::timeout(PROBE_BOUND, futures_util::future::select_ok(asks))
        .await
        .is_ok_and(|first| first.is_ok())
}

/// Closes the watch however its task ends: a slot left open would bar every later watch.
struct Closing;

impl Drop for Closing {
    fn drop(&mut self) {
        *watch() = None;
    }
}

async fn run(targets: Vec<String>) {
    let closing = Closing;
    let mut rule = Rule::new(Instant::now());
    let told = loop {
        let up = reachable(&targets).await;
        INTERNET_UP.store(up, Relaxed);
        let dry = watch().unwrap_or_default();
        match rule.observe(Instant::now(), up, dry) {
            Step::Wait => {}
            Step::Lost => tell(false, true),
            Step::Back => break true,
            Step::Forget => break false,
        }
        tokio::time::sleep(PROBE_EVERY).await;
    };
    // Closed before the answer: a later ask opens a watch, an earlier one hears this. A page
    // waiting on a blip too short to tell is owed it as well.
    drop(closing);
    tell(true, told);
}

/// The notice is up: a page that reloads asks for it.
static SHOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn tell_again() {
    if SHOWN.load(Relaxed) {
        tell(false, true);
    }
}

/// To the page alone: the OS controls and Connect have no notice to show. `notice`: whether
/// the listener is owed the message.
fn tell(online: bool, notice: bool) {
    if notice {
        SHOWN.store(!online, Relaxed);
    }
    crate::vprintln!("[NET]    internet answers: {online}, notice: {notice}");
    let event = crate::bridge::PlayerBridgeEvent::network_link(online, notice);
    crate::ui::flush::post_player_event(event);
}

#[cfg(test)]
#[path = "../../tests/unit/audio/outage.rs"]
mod tests;
