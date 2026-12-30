//! Tests for `src/audio/outage.rs`, attached to it by `#[path]`.

use super::*;

const SECOND: Duration = Duration::from_secs(1);

/// What the rule says to one probe a second: `+` answered, `-` not.
fn told(probes: &str) -> Vec<(usize, Step)> {
    let start = Instant::now();
    let mut rule = Rule::new(start);
    let mut told = Vec::new();
    for (second, probe) in probes.chars().enumerate() {
        let step = rule.observe(start + SECOND * second as u32, probe == '+', false);
        if step != Step::Wait {
            told.push((second, step));
        }
        if matches!(step, Step::Back | Step::Forget) {
            break;
        }
    }
    told
}

/// A blip shows nothing, and a loss inside the 5 s of a recovery shows nothing new.
#[test]
fn only_losses_and_recoveries_that_last_are_told() {
    assert_eq!(told("----+"), [(4, Step::Forget)]);
    assert_eq!(
        told("------+++--++++++"),
        [(5, Step::Lost), (16, Step::Back)]
    );
}

/// The PC sleeping between two attempts is no time the listener waited.
#[test]
fn a_sleep_spends_none_of_the_five_minutes() {
    let start = Instant::now();
    let woke = start + Duration::from_secs(3600);
    let mut patience = Patience::default();
    patience.next(start, Waiter::Listener, true);
    assert_ne!(patience.next(woke, Waiter::Listener, true), Retry::GiveUp);
}

/// Attempts two seconds apart until it gives up, counted.
fn attempts(waiter: Waiter, offline: bool, limit: u32) -> Option<u32> {
    let start = Instant::now();
    let mut patience = Patience::default();
    (0..limit).find(|n| patience.next(start + SECOND * 2 * *n, waiter, offline) == Retry::GiveUp)
}

/// Five minutes are for a listener with no internet. A host that is down with internet up, and
/// a load, give up as before; a listener who paused is never given up on.
#[test]
fn only_a_listener_without_internet_is_waited_for() {
    assert_eq!(attempts(Waiter::Listener, true, 1000), Some(150));
    assert_eq!(attempts(Waiter::Listener, false, 1000), Some(TRIES));
    assert_eq!(attempts(Waiter::Loader, true, 1000), Some(TRIES));
    assert_eq!(attempts(Waiter::Nobody, true, 1000), None);
}

/// The failing url's path and query can be a credential: the probe sends neither.
#[test]
fn a_probe_names_the_origin_alone() {
    assert_eq!(
        targets("https://user:pass@media.example/a/secret.flac?token=SECRET"),
        ["https://media.example"]
    );
}
