//! Tests for `src/util/latest_slot.rs`, attached to it by `#[path]`.

use super::LatestSlot;

#[test]
fn a_flood_owes_one_wake_up_and_keeps_the_newest() {
    let slot = LatestSlot::default();
    let owed: Vec<bool> = ["a", "b", "c"].into_iter().map(|id| slot.put(id)).collect();
    assert_eq!(owed, [true, false, false]);

    assert_eq!(slot.take(), Some("c"));
    assert_eq!(slot.take(), None);
    assert!(slot.put("d"), "asked after the take: a new wake-up is owed");
    assert_eq!(slot.take(), Some("d"));
}
