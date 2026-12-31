//! Tests for `src/player/alsa/lent.rs`, attached to it by `#[path]`.

use super::*;
use crate::player::pulse::tests::sink_of;

/// TIDAL moves the music to the default output when the one it plays on leaves the list.
#[test]
fn the_outputs_of_a_borrowed_card_stay_listed_until_it_is_unplugged() {
    let now = Instant::now();
    let returning = Some(now + Duration::from_secs(1));
    let (usb, card) = (["usb"].as_slice(), ["speakers", "headphones"].as_slice());
    let all = ["usb", "speakers", "headphones"].as_slice();
    // (listed by the server, given back, plugged in) -> (shown, loan over)
    for (listed, due, plugged, shown, over) in [
        (usb, None, true, all, false),
        (card, None, true, card, false),
        (usb, returning, true, all, false),
        // PulseAudio still lists the card it lent.
        (all, None, false, usb, false),
        (usb, returning, false, usb, true),
    ] {
        let lent = Lent {
            played: "headphones".into(),
            sinks: card.iter().map(|name| sink_of(7, name)).collect(),
            due,
        };
        let sinks = listed
            .iter()
            .map(|name| sink_of(if card.contains(name) { 7 } else { 1 }, name))
            .collect();

        let (list, ended) = merge(sinks, &lent, plugged, now);

        let names: Vec<&str> = list.iter().map(|sink| sink.name.as_str()).collect();
        assert_eq!((names.as_slice(), ended), (shown, over), "{listed:?}");
    }
}
