//! Tests for `src/db/admission.rs`, attached to it by `#[path]`.

use super::{Admission, PER_SOURCE_BYTES, PER_SOURCE_OPS, Refusal, TOTAL_BYTES};

#[test]
fn a_source_is_refused_past_its_own_allowance() {
    let admission = Admission::default();
    let held: Vec<_> = (0..PER_SOURCE_OPS)
        .map(|_| admission.admit("a", 1).expect("within its allowance"))
        .collect();

    assert_eq!(admission.admit("a", 1).err(), Some(Refusal::SourceBusy));
    assert!(
        admission.admit("b", 1).is_ok(),
        "another source is not held back"
    );
    drop(held);
}

/// A few huge requests spend an allowance the count alone would not.
#[test]
fn bytes_spend_the_allowance_of_a_source_and_of_all_of_them() {
    let admission = Admission::default();
    let first = admission.admit("a", PER_SOURCE_BYTES).unwrap();
    assert_eq!(admission.admit("a", 1).err(), Some(Refusal::SourceBusy));

    // Two full sources spend the total.
    let second = admission
        .admit("b", TOTAL_BYTES - PER_SOURCE_BYTES)
        .unwrap();
    assert_eq!(admission.admit("c", 1).err(), Some(Refusal::ActorBusy));
    drop((first, second));
}

/// A leak would refuse the source forever.
#[test]
fn every_place_comes_back_when_its_operation_ends() {
    let admission = Admission::default();
    drop(admission.admit("a", 10).unwrap());

    let ledger = admission.locked();
    assert!(ledger.per_source.is_empty(), "{:?}", ledger.per_source);
    assert_eq!((ledger.total.ops, ledger.total.bytes), (0, 0));
}
