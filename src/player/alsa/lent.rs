//! The outputs of a borrowed card. PipeWire delists them for the loan, and TIDAL, seeing the
//! played one leave, would move to the default output: they stay listed here.

use crate::player::pulse::{self, Sink};
use crate::player::thread::output::is_default_selector;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long the server may take to list the outputs of a card given back.
const RETURN_WAIT: Duration = Duration::from_secs(3);
const LOOK_AGAIN: Duration = Duration::from_millis(20);

struct Lent {
    /// The output the music plays on.
    played: String,
    /// Every output of the card.
    sinks: Vec<Sink>,
    /// When the outputs should be listed again, once the card is given back.
    due: Option<Instant>,
}

static LENT: Mutex<Option<Lent>> = Mutex::new(None);

fn lent() -> MutexGuard<'static, Option<Lent>> {
    LENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before the card is asked for: its outputs leave the list the moment it is lent.
pub(super) fn borrowed(played: &Sink, sinks: Vec<Sink>) {
    *lent() = Some(Lent {
        played: played.name.clone(),
        sinks,
        due: None,
    });
}

pub(super) fn returned() {
    if let Some(lent) = lent().as_mut() {
        lent.due = Some(Instant::now() + RETURN_WAIT);
    }
}

/// Whether the card was pulled out while borrowed.
pub(in crate::player) fn unplugged() -> bool {
    lent()
        .as_ref()
        .is_some_and(|lent| lent.due.is_none() && !plugged(lent))
}

/// Whether the card's control node exists: the device watch follows it, the first node to go.
fn plugged(lent: &Lent) -> bool {
    lent.sinks
        .iter()
        .filter_map(|sink| sink.pcm)
        .any(|pcm| std::path::Path::new(&format!("/dev/snd/controlC{}", pcm.card)).exists())
}

/// The server's list with the borrowed outputs in it, or without those of an unplugged card. The
/// loan lasts until the card is given back, for `unplugged` to report the loss.
pub(in crate::player) fn complete(listed: Vec<Sink>) -> Vec<Sink> {
    let mut lent = lent();
    let (list, over) = match lent.as_ref() {
        Some(lent) => merge(listed, lent, plugged(lent), Instant::now()),
        None => return listed,
    };
    if over {
        *lent = None;
    }
    list
}

/// The list to show, and whether the loan is over.
fn merge(mut listed: Vec<Sink>, lent: &Lent, plugged: bool, now: Instant) -> (Vec<Sink>, bool) {
    if !plugged {
        // PulseAudio lists them a moment longer, and TIDAL would pick the lost one again.
        let all = listed.len();
        listed.retain(|sink| !lent.sinks.contains(sink));
        let left = listed.len() == all;
        return (listed, lent.due.is_some_and(|due| left || now >= due));
    }
    let gone = |sink: &&Sink| listed.iter().all(|it| it.name != sink.name);
    let missing: Vec<Sink> = lent.sinks.iter().filter(gone).cloned().collect();
    if missing.is_empty() {
        return (listed, lent.due.is_some());
    }
    if lent.due.is_some_and(|due| now >= due) {
        return (listed, true);
    }
    // What PipeWire lists when no card is left.
    listed.retain(|sink| sink.name != "auto_null");
    listed.extend(missing);
    (listed, false)
}

/// Waits for an output of a card just given back: opened sooner, it would not be found. A request
/// for the default output waits for the played one, which the server puts back as its default.
pub(in crate::player) fn wait_for_return(device_id: Option<&str>) {
    let awaited = || {
        let lent = lent();
        let lent = lent.as_ref().filter(|lent| lent.due.is_some())?;
        let id = device_id.filter(|id| !is_default_selector(id));
        let name = id.unwrap_or(&lent.played);
        let ours = lent.sinks.iter().any(|sink| sink.name == name);
        ours.then(|| name.to_string())
    };
    while let Some(name) = awaited() {
        let Some(listed) = pulse::sinks() else {
            return;
        };
        let back = listed.iter().any(|sink| sink.name == name);
        // Ends the loan once every output is listed, or past its time.
        drop(complete(listed));
        if back {
            return;
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/alsa/lent.rs"]
mod tests;
