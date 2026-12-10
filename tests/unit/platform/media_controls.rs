//! Tests for `src/platform/media_controls.rs`, attached to it by `#[path]`.

use std::time::{Duration, Instant};

use souvlaki::MediaPlayback;

use super::pacing::{Next, Out, Pacing};
use super::{Announced, FIELD_MAX_BYTES, os_playback};
use crate::player::PlaybackState;

/// The Linux spacing, where the queue behind the OS call grows.
const LINUX_GAP: Duration = Duration::from_millis(1010);

fn label(out: &Out) -> String {
    match out {
        Out::Metadata(announced) => announced.title.clone(),
        Out::Playback(MediaPlayback::Playing { .. }) => "Playing".into(),
        Out::Playback(MediaPlayback::Paused { .. }) => "Paused".into(),
        Out::Playback(MediaPlayback::Stopped) => "Stopped".into(),
    }
}

/// Feeds `offers` (time in ms, state, in order) to the pacing and its delayed task, assuming every
/// OS call succeeds. Returns each send with its time in ms.
fn run(gap: Duration, offers: Vec<(u64, PlaybackState)>) -> Vec<(u64, String)> {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let ms = |when: Instant| u64::try_from((when - t0).as_millis()).unwrap();
    let mut pacing = Pacing::new(gap);
    let mut armed: Option<Instant> = None;
    let mut sent = Vec::new();
    let mut pump = |pacing: &mut Pacing, armed: &mut Option<Instant>, now: Instant| loop {
        match pacing.next(now) {
            Next::Idle => break,
            Next::WaitFor(delay) => {
                *armed = Some(now + delay);
                break;
            }
            Next::Send(out) => {
                sent.push((ms(now), label(&out)));
                pacing.sent(out, true, now);
            }
        }
    };
    for (when, state) in offers {
        let now = at(when);
        while let Some(due) = armed.filter(|due| *due <= now) {
            armed = None;
            pump(&mut pacing, &mut armed, due);
        }
        let changed = pacing.offer_playback(os_playback(state).0);
        if changed && armed.is_none() {
            pump(&mut pacing, &mut armed, now);
        }
    }
    while let Some(due) = armed.take() {
        pump(&mut pacing, &mut armed, due);
    }
    sent
}

#[test]
fn alternating_states_reach_the_os_once_per_gap_ending_on_the_latest() {
    let flood: Vec<_> = (0..3000)
        .map(|at| {
            let state = if at % 2 == 0 {
                PlaybackState::Active
            } else {
                PlaybackState::Paused
            };
            (at, state)
        })
        .collect();

    let sent = run(LINUX_GAP, flood);

    assert!(sent.len() <= 4, "{sent:?}");
    for pair in sent.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= 1010, "{sent:?}");
    }
    assert_eq!(sent.last().map(|(_, what)| what.as_str()), Some("Paused"));
}

/// The page chooses these strings; a cut cover URL would name another resource.
#[test]
fn fields_are_cut_on_a_character_boundary_and_a_long_cover_is_dropped() {
    // The leading byte puts the bound inside a character.
    let long = format!("a{}", "é".repeat(FIELD_MAX_BYTES));
    let cut = Announced::bounded(&long, &long, &long, None, None);
    let kept = format!("a{}", "é".repeat(FIELD_MAX_BYTES / 2 - 1));
    assert_eq!(
        (cut.title, cut.artist, cut.album),
        (kept.clone(), kept.clone(), kept)
    );

    let cover = |len: usize| {
        let url = format!("https://a.example/{}", "c".repeat(len));
        Announced::bounded("", "", "", Some(&url), None).cover_url
    };
    assert!(cover(16).is_some());
    assert_eq!(cover(FIELD_MAX_BYTES), None);
}
