//! Tests for `src/connect/ws/intake.rs`, attached to it by `#[path]`.

use super::*;

fn lan(host: u8) -> IpAddr {
    IpAddr::from([192, 168, 1, host])
}

fn roster_of(total: usize) -> Roster {
    Roster::new(NonZeroUsize::new(total).unwrap())
}

/// A flood from one address, however long, displaces only its own sockets: the phone keeps its
/// seat, and the count never passes the bound, even before an evicted socket ends.
#[test]
fn a_flood_from_one_source_never_displaces_another() {
    let mut roster = roster_of(4);
    let phone = 1;
    assert_eq!(roster.arrive(phone, lan(10)), Arrival::Take);
    for id in 2..200 {
        assert_ne!(
            roster.arrive(id, lan(66)),
            Arrival::Evict(phone),
            "socket {id} displaced the phone"
        );
        assert!(
            roster.seats.len() <= 4,
            "{} seats held for 4",
            roster.seats.len()
        );
    }
}
